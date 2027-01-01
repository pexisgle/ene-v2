//! Integration tests proving the unified `remoc` plugin contract over:
//!
//! 1. remoc's local use ([`PluginHandle::local`]), where no transport and no
//!    encoding exist at all,
//! 2. an in-memory `tokio::io::duplex`, which speaks the real wire format, and
//! 3. a dedicated out-of-process IPC channel (Windows Named Pipe / Unix Domain
//!    Socket) against the standalone `ene-prototype-plugin` binary.

use ene_domain::id::{CompanionId, ConnectionId, PluginId, TurnId, WorkSessionId};
use ene_domain::safety::{CallScope, CallTarget, FrozenCall, StimulusKind, ToolApprovalContext};
use ene_domain::types::{LocalizedText, ModelPriority, WorkOrigin};
use ene_plugin_abi::actions::ActionError;
use ene_plugin_abi::descriptor::{DataClass, HookEvent, HookSubscription, PluginDescriptor};
use ene_plugin_abi::hooks::{
    BeforeToolInput, BeforeToolVerdict, BeforeTurnInput, PromptContribution,
};
use ene_plugin_abi::host::{
    ActionRpcError, BinaryReceiver, Bytes, DeltaSender, Extension, HostContext, HostPlugin,
    IndexDocument, ModelProvider, PluginHandle, ProviderProbeResult, ProviderRpcError, RpcError,
    SessionControl, SessionExports, WireCodec, recv_bytes, send_bytes,
};
use ene_plugin_abi::model::{
    AssistantContent, AssistantMessage, EmbeddingRequest, EmbeddingResponse, FinishReason,
    LanguageRequest, LanguageResponse, Message, ProviderConnectionConfig, ProviderError,
    ProviderErrorKind, ProviderModelInfo, SttMeta, SttRequest, SttResponse, ToolChoice, TtsAudio,
    TtsRequest,
};
use ene_plugin_abi::rpc::{
    ABI_VERSION, connect_duplex, connect_duplex_with_abi, delta_channel, plugin_cfg,
    spawn_plugin_process,
};
use ene_plugin_abi::testing::{FakeHost, Responded};
use remoc::Connect;
use serde_json::{Map, Value, json};
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a test waits for a value the host pushes at a plugin.
const PUSH_TIMEOUT: Duration = Duration::from_secs(10);

/// A PCM buffer well past `remoc`'s 16 MiB default item size, which is exactly
/// what the binary channel exists for: a recording that big never fits one item.
const LARGE_PCM_BYTES: usize = 20 * 1024 * 1024;

/// The plugin the in-process tests drive: one declaration, and the shared state
/// its sessions report back into.
#[derive(Debug, Default)]
struct SamplePlugin {
    language_requests: Arc<Mutex<Vec<LanguageRequest>>>,
}

impl SamplePlugin {
    /// Every language call this plugin's sessions were asked for, in order.
    fn language_requests(&self) -> Vec<LanguageRequest> {
        self.language_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn descriptor() -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from("sample.rpc"),
            LocalizedText::Plain("Sample RPC Plugin".to_owned()),
            "0.1.0",
            LocalizedText::Plain("One plugin for every transport".to_owned()),
        );
        descriptor.hooks = vec![
            HookSubscription::critical(HookEvent::BeforeTool, 3_000).with_priority(10),
            HookSubscription::advisory(HookEvent::BeforeTurn, 3_000).with_priority(10),
        ];
        descriptor
    }
}

impl HostPlugin for SamplePlugin {
    fn descriptor(&self) -> PluginDescriptor {
        Self::descriptor()
    }

    fn start(
        &self,
        context: HostContext,
        _settings: Map<String, Value>,
    ) -> impl Future<Output = Result<SessionExports, RpcError>> + Send {
        let session = Arc::new(SampleSession {
            host: context,
            language_requests: Arc::clone(&self.language_requests),
        });
        std::future::ready(Ok(SessionExports::new()
            .with_extension(Arc::clone(&session))
            .with_model_provider(Arc::clone(&session))
            .with_shutdown(session)))
    }
}

/// What one started session holds: the host it reaches, and the state it reports
/// into so the test can read what it was asked.
struct SampleSession {
    host: HostContext,
    language_requests: Arc<Mutex<Vec<LanguageRequest>>>,
}

impl SampleSession {
    fn host(&self) -> &HostContext {
        &self.host
    }
}

impl std::fmt::Debug for SampleSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SampleSession").finish_non_exhaustive()
    }
}

impl SessionControl for SampleSession {}

impl Extension for SampleSession {
    async fn before_tool(&self, input: BeforeToolInput) -> Result<BeforeToolVerdict, RpcError> {
        if input.call.tool_name() == "rm_rf" {
            return Ok(BeforeToolVerdict::Deny {
                reason: "blocked by the sample plugin".to_owned(),
            });
        }
        Ok(BeforeToolVerdict::Allow)
    }

    /// Reads the erase generation, makes a model call, and reads it again: a
    /// bump that lands while the call is in flight is visible right away.
    async fn before_turn(&self, _input: BeforeTurnInput) -> Result<PromptContribution, RpcError> {
        let host = self.host();
        let before = host.erase_generation().map_err(RpcError::from)?;
        let response = host
            .model_language(language_request(), None)
            .await
            .map_err(RpcError::from)?;
        let after = host.erase_generation().map_err(RpcError::from)?;
        Ok(PromptContribution {
            static_prefix: Some(format!("gen={before}->{after}")),
            dynamic_tail: Some(response.text()),
        })
    }

    async fn invoke_action(&self, action: String, params: Value) -> Result<Value, ActionRpcError> {
        let host = self.host();
        match action.as_str() {
            // A nested JSON value, numbers of every shape and a non-ASCII string
            // come back exactly as they went in.
            "echo" => Ok(params),
            "missing" => Err(ActionError::not_found("no such record").into()),
            "erase.generation" => Ok(json!({ "generation": host.erase_generation()? })),
            "write_and_index" => {
                let applied = host
                    .storage_compare_and_set("k", None, Some(json!("v1")), DataClass::Settings)
                    .await?;
                let stored = host.storage_get("k").await?;
                host.index_put(IndexDocument {
                    id: "m1".to_owned(),
                    companion_id: None,
                    data_class: DataClass::Conversation,
                    text: "コーヒーを飲んだ".to_owned(),
                    metadata: json!({ "rank": 2 }),
                    embedding: None,
                    embedding_space_id: None,
                })
                .await?;
                Ok(json!({ "applied": applied, "stored": stored }))
            }
            "erase.data" => {
                host.storage_set("tmp", json!(1), DataClass::Conversation)
                    .await?;
                host.storage_delete("tmp").await?;
                let keys = host.storage_list(Some("k")).await?;
                Ok(json!({ "keys": keys }))
            }
            other => {
                Err(ActionError::invalid("action", format!("unknown action `{other}`")).into())
            }
        }
    }
}

impl ModelProvider for SampleSession {
    async fn list_models(
        &self,
        _connection: ProviderConnectionConfig,
    ) -> Result<Vec<ProviderModelInfo>, ProviderRpcError> {
        Ok(vec![ProviderModelInfo {
            id: "sample-v1".to_owned(),
            label: "Sample Model".to_owned(),
            modalities: Vec::new(),
            context_length: Some(8_192),
            max_output_tokens: None,
            supports_images: false,
            supports_tools: false,
        }])
    }

    async fn probe(
        &self,
        _connection: ProviderConnectionConfig,
    ) -> Result<ProviderProbeResult, ProviderRpcError> {
        Ok(ProviderProbeResult {
            reachable: true,
            detail: Some("ready".to_owned()),
            models: Vec::new(),
        })
    }

    async fn language(
        &self,
        _connection: ProviderConnectionConfig,
        request: LanguageRequest,
        delta_tx: Option<DeltaSender>,
    ) -> Result<LanguageResponse, ProviderRpcError> {
        self.language_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request);
        if let Some(delta_tx) = delta_tx {
            for chunk in ["こん", "にちは"] {
                drop(delta_tx.send(chunk.to_owned()).await);
            }
        }
        Ok(LanguageResponse {
            message: AssistantMessage::new(vec![AssistantContent::text("こんにちは")]),
            usage: None,
            finish_reason: Some(FinishReason::Stop),
        })
    }

    async fn embedding(
        &self,
        _connection: ProviderConnectionConfig,
        request: EmbeddingRequest,
    ) -> Result<EmbeddingResponse, ProviderRpcError> {
        Ok(EmbeddingResponse {
            vectors: request.input.iter().map(|_| vec![0.5, 0.25]).collect(),
            space_id: "sample-space".to_owned(),
            usage: None,
        })
    }

    /// Reads the PCM off its own channel and answers how much arrived: a
    /// recording past one wire item still arrives whole.
    async fn stt(
        &self,
        _connection: ProviderConnectionConfig,
        meta: SttMeta,
        pcm_s16le: BinaryReceiver,
    ) -> Result<SttResponse, ProviderRpcError> {
        let pcm = recv_bytes(pcm_s16le, ene_plugin_abi::host::MAX_AUDIO_BYTES).await?;
        Ok(SttResponse {
            text: format!("{} bytes at {} Hz", pcm.len(), meta.sample_rate),
            duration_seconds: 1.0,
        })
    }

    /// Answers text with one PCM byte per character, so the response direction
    /// travels the binary channel just as well. A `speak:<bytes>` request names
    /// the size of the audio it wants, which is how a test pushes it past the
    /// item ceiling.
    async fn tts(
        &self,
        _connection: ProviderConnectionConfig,
        request: TtsRequest,
    ) -> Result<TtsAudio, ProviderRpcError> {
        let pcm = match request.text.strip_prefix("speak:") {
            Some(size) => Bytes::from(vec![9u8; spoken_bytes(size)?]),
            None => Bytes::copy_from_slice(request.text.as_bytes()),
        };
        Ok(TtsAudio {
            pcm_s16le: send_bytes(pcm),
            sample_rate: 24_000,
            characters: request.text.chars().count() as u64,
        })
    }
}

/// How much PCM a `speak:<bytes>` request asks for.
fn spoken_bytes(size: &str) -> Result<usize, ProviderRpcError> {
    size.parse::<usize>().map_err(|_| {
        ProviderRpcError::from(ProviderError::new(
            ProviderErrorKind::UnsupportedInput,
            "the requested audio size is not a byte count",
        ))
    })
}

/// A plugin that declares a `before_tool` hook and starts a session offering no
/// extension: the descriptor promises what the session cannot answer.
#[derive(Debug)]
struct DeclaresOnlyHook;

impl DeclaresOnlyHook {
    fn descriptor() -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from("sample.declares"),
            LocalizedText::Plain("Declares Only".to_owned()),
            "0.1.0",
            LocalizedText::Plain("A hook the session cannot answer".to_owned()),
        );
        descriptor.hooks = vec![HookSubscription::critical(HookEvent::BeforeTool, 1_000)];
        descriptor
    }
}

impl HostPlugin for DeclaresOnlyHook {
    fn descriptor(&self) -> PluginDescriptor {
        Self::descriptor()
    }

    fn start(
        &self,
        _context: HostContext,
        _settings: Map<String, Value>,
    ) -> impl Future<Output = Result<SessionExports, RpcError>> + Send {
        std::future::ready(Ok(SessionExports::new()))
    }
}

fn sample_before_tool(name: &str) -> BeforeToolInput {
    BeforeToolInput {
        call: FrozenCall::new(
            CallTarget::Core,
            name.to_owned(),
            json!({ "arg": 1 }),
            CallScope::DialogueTurn {
                turn_id: TurnId::new_uuid(),
            },
        ),
        context: ToolApprovalContext {
            work_session_id: WorkSessionId::new_uuid(),
            goal: "verify the remoc rpc contract".to_owned(),
            origin: WorkOrigin::User,
            recent_observation_text: None,
            recent_turns: Vec::new(),
            answer: None,
            tool: None,
            work_folders: Vec::new(),
        },
    }
}

fn sample_before_turn() -> BeforeTurnInput {
    BeforeTurnInput {
        companion_id: CompanionId::from("ene"),
        is_work_session: false,
        user_text: Some("こんにちは".to_owned()),
        recent_summary: None,
        stimulus_text: None,
        context_scopes: Vec::new(),
    }
}

fn language_request() -> LanguageRequest {
    LanguageRequest {
        model: "sample-v1".to_owned(),
        messages: vec![Message::user("挨拶して")],
        tools: Vec::new(),
        tool_choice: ToolChoice::Auto,
        output_schema: None,
        reasoning: None,
        max_tokens: Some(64),
        temperature: Some(0.5),
        priority: ModelPriority::Interactive,
        local_only: false,
        cache_prefix_end: None,
        companion_id: None,
    }
}

fn sample_connection() -> ProviderConnectionConfig {
    ProviderConnectionConfig {
        connection_id: ConnectionId::from("conn-1"),
        adapter: "sample".to_owned(),
        endpoint: None,
        api_key: None,
        settings: Map::new(),
    }
}

/// One speech-to-text request over `pcm`, as the router splits one.
fn stt_request(pcm: Bytes) -> (SttMeta, Bytes) {
    SttRequest {
        model: "sample-v1".to_owned(),
        pcm_s16le: pcm,
        sample_rate: 16_000,
        language: Some("ja".to_owned()),
        priority: ModelPriority::Interactive,
    }
    .into_parts()
}

/// One text-to-speech request.
fn tts_request(text: &str) -> TtsRequest {
    TtsRequest {
        model: "sample-v1".to_owned(),
        text: text.to_owned(),
        voice_settings: Map::new(),
        priority: ModelPriority::Interactive,
    }
}

/// Drains the deltas of one streaming language call while it runs.
async fn streamed_text(
    provider: &ene_plugin_abi::host::ModelProviderClient<WireCodec>,
) -> anyhow::Result<(String, Vec<String>)> {
    let (delta_tx, mut delta_rx) = delta_channel();
    let call = provider.language(sample_connection(), language_request(), Some(delta_tx));
    let (response, deltas) = tokio::join!(call, async {
        let mut deltas = Vec::new();
        while let Ok(Some(delta)) = delta_rx.recv().await {
            deltas.push(delta);
        }
        deltas
    });
    Ok((response.map_err(anyhow::Error::new)?.text(), deltas))
}

#[tokio::test]
async fn local_handle_roundtrips_with_no_transport_at_all() -> anyhow::Result<()> {
    let plugin = Arc::new(SamplePlugin::default());
    let handle = PluginHandle::local(Arc::clone(&plugin));
    assert_eq!(handle.descriptor().id.as_str(), "sample.rpc");
    assert!(!handle.is_closed());
    assert!(
        handle.extension().is_none(),
        "a plugin that was not started offers nothing yet"
    );

    let host = Arc::new(FakeHost::new());
    // The bump lands while the plugin is waiting for its model call, so the
    // generation it reads afterwards can only have been pushed.
    let bumping = Arc::clone(&host);
    host.respond(move |_request| {
        bumping.bump_erase_generation();
        Box::pin(async { Responded::Text("hello".to_owned()) })
    });
    handle.initialize(host.context(), Map::new()).await?;

    let extension = handle
        .extension()
        .ok_or_else(|| anyhow::anyhow!("expected an extension"))?;
    assert_eq!(
        extension.before_tool(sample_before_tool("read")).await?,
        BeforeToolVerdict::Allow
    );
    assert!(matches!(
        extension.before_tool(sample_before_tool("rm_rf")).await?,
        BeforeToolVerdict::Deny { .. }
    ));

    // A hook reads the generation before and after a model call the fake host
    // bumps in the middle of: the push reached the plugin mid-flight.
    let contribution = extension.before_turn(sample_before_turn()).await?;
    assert_eq!(contribution.static_prefix.as_deref(), Some("gen=0->1"));
    assert_eq!(contribution.dynamic_tail.as_deref(), Some("hello"));

    // ActionError keeps its kind in process, so the HTTP layer still sees 404.
    // `anyhow` is what a handler returns, so `?` on a host call keeps the kind
    // too.
    let error = extension
        .invoke_action("missing".to_owned(), Value::Null)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected an ActionError"))?;
    assert_eq!(
        error.into_anyhow().downcast_ref::<ActionError>(),
        Some(&ActionError::not_found("no such record"))
    );

    // The host callbacks reach the fake host, and its state moves with them.
    let written = extension
        .invoke_action("write_and_index".to_owned(), Value::Null)
        .await?;
    assert_eq!(written["applied"], json!(true));
    assert_eq!(host.get("k"), Some(json!("v1")));
    assert_eq!(host.documents().len(), 1);

    let provider = handle
        .model_provider()
        .ok_or_else(|| anyhow::anyhow!("expected a model provider"))?;
    let (text, deltas) = streamed_text(&provider).await?;
    assert_eq!(text, "こんにちは");
    assert_eq!(deltas, vec!["こん", "にちは"]);
    assert_eq!(
        plugin.language_requests()[0].messages,
        vec![Message::user("挨拶して")]
    );

    handle.shutdown().await?;
    assert!(
        handle.extension().is_none(),
        "a stopped session offers nothing, instead of a client nobody answers"
    );
    Ok(())
}

#[tokio::test]
async fn duplex_roundtrip_carries_values_streams_and_binary() -> anyhow::Result<()> {
    let plugin = Arc::new(SamplePlugin::default());
    let handle = connect_duplex(Arc::clone(&plugin)).await?;
    assert_eq!(handle.descriptor().id.as_str(), "sample.rpc");

    let host = Arc::new(FakeHost::new());
    handle.initialize(host.context(), Map::new()).await?;
    let extension = handle
        .extension()
        .ok_or_else(|| anyhow::anyhow!("expected an extension"))?;

    // A nested serde_json::Value survives CBOR with every number intact.
    let echoed = extension
        .invoke_action(
            "echo".to_owned(),
            json!({
                "text": "外部送信です",
                "nested": { "count": 3, "ratio": 0.25 },
                "items": [1, 2, 3],
            }),
        )
        .await?;
    assert_eq!(echoed["text"], json!("外部送信です"));
    assert_eq!(echoed["nested"]["ratio"], json!(0.25));
    assert_eq!(echoed["items"], json!([1, 2, 3]));

    assert_eq!(
        extension.before_tool(sample_before_tool("rm_rf")).await?,
        BeforeToolVerdict::Deny {
            reason: "blocked by the sample plugin".to_owned(),
        },
        "a verdict crosses the wire"
    );

    // ActionError keeps its kind across the wire, and stays downcastable for the
    // HTTP layer once it is back in `anyhow`.
    let error = extension
        .invoke_action("missing".to_owned(), Value::Null)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected an ActionError"))?;
    assert!(matches!(
        error,
        ActionRpcError::Action(ActionError::NotFound(_))
    ));
    let error = extension
        .invoke_action("missing".to_owned(), Value::Null)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected an ActionError"))?;
    assert_eq!(
        error.into_anyhow().downcast_ref::<ActionError>(),
        Some(&ActionError::not_found("no such record"))
    );

    // The host callbacks come back over the same connection, and what they wrote
    // is visible in the host's own store afterwards.
    let written = extension
        .invoke_action("write_and_index".to_owned(), Value::Null)
        .await?;
    assert_eq!(written["applied"], json!(true));
    assert_eq!(written["stored"], json!("v1"));
    assert_eq!(host.get("k"), Some(json!("v1")));
    assert_eq!(host.documents().len(), 1);
    let listed = extension
        .invoke_action("erase.data".to_owned(), Value::Null)
        .await?;
    assert_eq!(listed["keys"], json!(["k"]));

    let provider = handle
        .model_provider()
        .ok_or_else(|| anyhow::anyhow!("expected a model provider"))?;
    let (text, deltas) = streamed_text(&provider).await?;
    assert_eq!(text, "こんにちは");
    assert_eq!(
        deltas,
        vec!["こん", "にちは"],
        "deltas stream over the wire"
    );
    let received = plugin.language_requests();
    assert_eq!(received[0].messages, vec![Message::user("挨拶して")]);
    assert_eq!(received[0].temperature, Some(0.5));

    let embeddings = provider
        .embedding(
            sample_connection(),
            EmbeddingRequest {
                model: "sample-v1".to_owned(),
                input: vec!["猫".to_owned(), "犬".to_owned()],
                purpose: ene_domain::types::EmbeddingPurpose::Query,
                priority: ModelPriority::Interactive,
                local_only: false,
            },
        )
        .await?;
    assert_eq!(embeddings.vectors, vec![vec![0.5, 0.25], vec![0.5, 0.25]]);

    // A small PCM buffer, both ways.
    let (meta, pcm) = stt_request(Bytes::from(vec![7u8; 4_096]));
    let heard = provider
        .stt(sample_connection(), meta, send_bytes(pcm))
        .await?;
    assert_eq!(heard.text, "4096 bytes at 16000 Hz");
    let spoken = provider
        .tts(sample_connection(), tts_request("こんにちは"))
        .await?
        .into_response(ene_plugin_abi::host::MAX_AUDIO_BYTES)
        .await?;
    assert_eq!(
        spoken.pcm_s16le,
        Bytes::copy_from_slice("こんにちは".as_bytes())
    );

    handle.shutdown().await?;
    Ok(())
}

/// The binary channel exists so a recording or an answer past `remoc`'s 16 MiB
/// default item size still crosses: the PCM streams in chunks, both ways.
#[tokio::test]
async fn a_twenty_mebibyte_pcm_rounds_trips_both_ways_over_duplex() -> anyhow::Result<()> {
    // The proof needs a buffer past the item ceiling, which `remoc` checks
    // before it encodes anything.
    const { assert!(LARGE_PCM_BYTES > remoc::rch::DEFAULT_MAX_ITEM_SIZE) };
    let handle = connect_duplex(Arc::new(SamplePlugin::default())).await?;
    let host = Arc::new(FakeHost::new());
    handle.initialize(host.context(), Map::new()).await?;
    let provider = handle
        .model_provider()
        .ok_or_else(|| anyhow::anyhow!("expected a model provider"))?;

    // Speaking: the recording streams in over its own channel.
    let pcm = Bytes::from(vec![7u8; LARGE_PCM_BYTES]);
    let (meta, audio) = stt_request(pcm.clone());
    let heard = provider
        .stt(sample_connection(), meta, send_bytes(audio))
        .await?;
    assert_eq!(heard.text, format!("{} bytes at 16000 Hz", pcm.len()));

    // Hearing: the answer streams back the same way.
    let spoken = provider
        .tts(
            sample_connection(),
            tts_request(&format!("speak:{LARGE_PCM_BYTES}")),
        )
        .await?
        .into_response(ene_plugin_abi::host::MAX_AUDIO_BYTES)
        .await?;
    assert_eq!(spoken.pcm_s16le.len(), LARGE_PCM_BYTES);
    assert_eq!(
        spoken.pcm_s16le.first().copied(),
        Some(9),
        "the audio arrived whole, not truncated"
    );
    assert_eq!(
        spoken.pcm_s16le.last().copied(),
        Some(9),
        "the audio arrived whole, not truncated"
    );
    Ok(())
}

#[tokio::test]
async fn erase_generation_is_pushed_over_ipc_without_any_hook() -> anyhow::Result<()> {
    let handle = connect_duplex(Arc::new(SamplePlugin::default())).await?;
    let host = Arc::new(FakeHost::new());
    handle.initialize(host.context(), Map::new()).await?;
    let extension = handle
        .extension()
        .ok_or_else(|| anyhow::anyhow!("expected an extension"))?;

    let generation = |value: &Value| value["generation"].as_u64();
    let before = extension
        .invoke_action("erase.generation".to_owned(), Value::Null)
        .await?;
    assert_eq!(generation(&before), Some(0));

    // No `on_history_erased` and no `before_turn` are called: the push alone
    // must reach a plugin that is deep in its own background work.
    host.bump_erase_generation();
    let pushed = tokio::time::timeout(PUSH_TIMEOUT, async {
        loop {
            let now = extension
                .invoke_action("erase.generation".to_owned(), Value::Null)
                .await?;
            if generation(&now) == Some(1) {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    pushed.map_err(|_| anyhow::anyhow!("the erase generation was never pushed"))??;
    Ok(())
}

/// A descriptor that announces a hook its session cannot answer is refused at
/// start, not silently accepted: a `critical` hook nobody answers would fail
/// closed on every call.
#[tokio::test]
async fn a_session_offering_less_than_its_descriptor_is_refused() -> anyhow::Result<()> {
    let handle = PluginHandle::local(Arc::new(DeclaresOnlyHook));
    let host = Arc::new(FakeHost::new());
    let error = handle
        .initialize(host.context(), Map::new())
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("a session without an extension must be refused"))?;
    assert!(
        error.to_string().contains("no extension"),
        "the error says what the session is missing: {error}"
    );
    assert!(
        handle.extension().is_none(),
        "the refused session is let go of, not kept half-started"
    );
    Ok(())
}

/// A link that broke must make the erase generation an error, never a made-up
/// `0`: a plugin that read `0` would file its work as current and write back
/// what the person erased.
#[tokio::test]
async fn a_broken_link_makes_the_erase_generation_an_error() -> anyhow::Result<()> {
    let host = Arc::new(FakeHost::new());
    // The context keeps its host watch sender in this process; only the receiver
    // travels over the link, exactly as it does into a plugin.
    let handed = host.context();
    let (host_io, plugin_io) = tokio::io::duplex(64 * 1024);
    let (plugin_read, plugin_write) = tokio::io::split(plugin_io);
    let (host_read, host_write) = tokio::io::split(host_io);
    // Both halves handshake at once, as two ends of one link do.
    let (plugin_side, host_side) = tokio::join!(
        Connect::io::<_, _, HostContext, (), WireCodec>(plugin_cfg(), plugin_read, plugin_write),
        Connect::io::<_, _, (), HostContext, WireCodec>(plugin_cfg(), host_read, host_write),
    );
    let (plugin_conn, mut plugin_tx, _plugin_rx) = plugin_side?;
    let plugin_conn = tokio::spawn(async move {
        drop(plugin_conn.await);
    });
    let (host_conn, _host_tx, mut host_rx) = host_side?;
    let host_conn = tokio::spawn(async move {
        drop(host_conn.await);
    });

    plugin_tx.send(handed).await?;
    let received = host_rx
        .recv()
        .await?
        .ok_or_else(|| anyhow::anyhow!("the context arrived over the link"))?;
    assert_eq!(
        received.erase_generation()?,
        0,
        "the generation arrives over the link"
    );

    // The push reaches the far side without a call.
    host.bump_erase_generation();
    tokio::time::timeout(PUSH_TIMEOUT, async {
        while received.erase_generation().as_ref().copied().ok() != Some(1) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the erase generation was never pushed"))?;

    // The link goes: from here on the read is an error, never the stale `0` the
    // plugin never received.
    plugin_conn.abort();
    drop(plugin_conn.await);
    drop(plugin_tx);
    tokio::time::timeout(PUSH_TIMEOUT, async {
        while received.erase_generation().is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("a broken link still answered a generation"))?;
    assert!(
        received.erase_generation().is_err(),
        "and it stays an error, never a made-up zero"
    );
    host_conn.abort();
    drop(host_conn.await);
    Ok(())
}

#[tokio::test]
async fn duplex_abi_mismatch_is_rejected_cleanly() -> anyhow::Result<()> {
    let error = connect_duplex_with_abi(Arc::new(SamplePlugin::default()), ABI_VERSION + 1)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("a mismatched ABI must be rejected"))?;
    assert!(
        error.to_string().contains("ABI version mismatch"),
        "the error names the mismatch: {error}"
    );
    Ok(())
}

#[tokio::test]
async fn external_process_over_dedicated_ipc_works_and_isolates_crashes() -> anyhow::Result<()> {
    let exe = Path::new(env!("CARGO_BIN_EXE_ene-prototype-plugin"));
    let handle = Arc::new(spawn_plugin_process(exe, std::iter::empty::<&str>()).await?);
    assert_eq!(handle.descriptor().id.as_str(), "ext.prototype");

    let host = Arc::new(FakeHost::new());
    host.set_timezone("Asia/Tokyo");
    host.seed("prefix_note", json!("外部プラグイン先頭メモ"));
    handle.initialize(host.context(), Map::new()).await?;

    let extension = handle
        .extension()
        .ok_or_else(|| anyhow::anyhow!("expected an extension"))?;

    // Hooks answer despite the child's `println!` noise, and their host callbacks
    // land in the host's store.
    assert_eq!(
        extension
            .before_tool(sample_before_tool("safe_read"))
            .await?,
        BeforeToolVerdict::Allow
    );
    assert!(matches!(
        extension.before_tool(sample_before_tool("forbidden")).await?,
        BeforeToolVerdict::Deny { reason } if reason.contains("external remoc plugin")
    ));
    assert_eq!(host.get("tool_checks"), Some(json!(2)));

    let contribution = extension.before_turn(sample_before_turn()).await?;
    assert_eq!(
        contribution.static_prefix.as_deref(),
        Some("外部プラグイン先頭メモ")
    );
    assert_eq!(contribution.dynamic_tail.as_deref(), Some("tz=Asia/Tokyo"));

    // KV compare and set, and the hybrid index, across a real process boundary.
    let written = extension
        .invoke_action("kv.cas".to_owned(), json!({ "key": "note", "value": "v" }))
        .await?;
    assert_eq!(written["applied"], json!(true));
    assert_eq!(written["stored"], json!("v"));
    let indexed = extension
        .invoke_action(
            "index.roundtrip".to_owned(),
            json!({ "text": "雨の日に公園を散歩した" }),
        )
        .await?;
    assert_eq!(indexed["hits"].as_array().map(Vec::len), Some(1));

    // ActionError keeps its kind across the OS process boundary.
    let error = extension
        .invoke_action("error.not_found".to_owned(), Value::Null)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected an ActionError"))?;
    assert!(matches!(
        error.into_anyhow().downcast_ref::<ActionError>(),
        Some(ActionError::NotFound(_))
    ));

    extension
        .invoke_action("stimulus.emit".to_owned(), Value::Null)
        .await?;
    assert_eq!(host.emitted().len(), 1);
    assert_eq!(host.emitted()[0].kind, StimulusKind::PluginEvent);

    // Streaming and binary PCM over the OS IPC channel.
    let provider = handle
        .model_provider()
        .ok_or_else(|| anyhow::anyhow!("expected a model provider"))?;
    let (text, deltas) = streamed_text(&provider).await?;
    assert_eq!(text, "こんにちは！");
    assert_eq!(deltas, vec!["こん", "にち", "は！"]);

    let (meta, pcm) = stt_request(Bytes::from(vec![3u8; 256 * 1024]));
    let heard = provider
        .stt(sample_connection(), meta, send_bytes(pcm.clone()))
        .await?;
    assert_eq!(
        heard.text,
        format!("{} bytes at 16000 Hz", pcm.len()),
        "the recording crossed the process boundary"
    );
    let spoken = provider
        .tts(sample_connection(), tts_request("こんにちは"))
        .await?
        .into_response(ene_plugin_abi::host::MAX_AUDIO_BYTES)
        .await?;
    assert_eq!(
        spoken.pcm_s16le,
        Bytes::copy_from_slice("こんにちは".as_bytes())
    );

    // Killing the child ends the plugin, and the host notices without making
    // another call.
    handle.kill_process().await?;
    tokio::time::timeout(PUSH_TIMEOUT, handle.closed())
        .await
        .map_err(|_| anyhow::anyhow!("the handle never reported the dead plugin"))?;
    assert!(handle.is_closed());
    assert!(
        extension
            .before_tool(sample_before_tool("safe_read"))
            .await
            .is_err(),
        "a call after the child died fails cleanly instead of hanging"
    );
    Ok(())
}

#[tokio::test]
async fn external_process_bad_abi_is_rejected_at_the_handshake() -> anyhow::Result<()> {
    let exe = Path::new(env!("CARGO_BIN_EXE_ene-prototype-plugin"));
    let error = spawn_plugin_process(exe, ["--bad-abi"])
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("a child with the wrong ABI must fail the handshake"))?;
    assert!(
        error.to_string().contains("ABI version mismatch"),
        "the handshake error names the mismatch: {error}"
    );
    Ok(())
}
