//! Standalone external Rust plugin prototype, speaking the same contract as a
//! built-in plugin over a dedicated IPC channel (Windows Named Pipe / Unix
//! Domain Socket).
//!
//! Demonstrates that an external plugin binary:
//! - needs no host recompilation and no generated schema,
//! - implements the very same [`HostPlugin`] a built-in plugin implements, whose
//!   session answers [`Extension`], [`ModelProvider`] and [`SessionControl`],
//! - keeps `stdout`/`stderr` out of the RPC stream (`println!` noise never
//!   corrupts a frame), and
//! - rejects an ABI version mismatch cleanly via `--bad-abi`.

use ene_domain::id::PluginId;
use ene_domain::safety::{Stimulus, StimulusKind};
use ene_domain::types::{LocalizedText, Modality, Urgency};
use ene_plugin_abi::actions::ActionError;
use ene_plugin_abi::descriptor::{
    DataClass, HookEvent, HookSubscription, PluginDescriptor, ProviderDecl,
};
use ene_plugin_abi::hooks::{
    BeforeToolInput, BeforeToolVerdict, BeforeTurnInput, PromptContribution,
};
use ene_plugin_abi::host::{
    ActionRpcError, BinaryReceiver, Bytes, DeltaSender, Extension, HostContext, HostPlugin,
    IndexDocument, IndexQuery, MAX_AUDIO_BYTES, ModelProvider, ProviderProbeResult,
    ProviderRpcError, RpcError, SessionControl, SessionExports, recv_bytes, send_bytes,
};
use ene_plugin_abi::model::{
    AssistantContent, AssistantMessage, FinishReason, LanguageRequest, LanguageResponse,
    ProviderConnectionConfig, ProviderModelInfo, SttMeta, SttResponse, TokenUsage, TtsAudio,
    TtsRequest,
};
use ene_plugin_abi::rpc::{ABI_VERSION, serve_from_env, serve_from_env_with_abi};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

/// The plugin itself: one declaration, and a session started from it whenever
/// the host enables the plugin.
#[derive(Debug, Default)]
struct PrototypePlugin;

impl PrototypePlugin {
    /// The single declaration this plugin makes.
    fn descriptor() -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from("ext.prototype"),
            LocalizedText::ja_en("プロトタイプ外部プラグイン", "Prototype External Plugin"),
            env!("CARGO_PKG_VERSION"),
            LocalizedText::Plain("Unified remoc RPC external plugin prototype".to_owned()),
        );
        descriptor.hooks = vec![
            HookSubscription::critical(HookEvent::BeforeTool, 5_000).with_priority(50),
            HookSubscription::advisory(HookEvent::BeforeTurn, 5_000),
            HookSubscription::advisory(HookEvent::OnHistoryErased, 5_000),
        ];
        descriptor.providers = vec![ProviderDecl {
            id: "proto-echo".to_owned(),
            label: LocalizedText::Plain("Prototype Echo".to_owned()),
            modalities: vec![Modality::Language, Modality::Stt, Modality::Tts],
            settings: Vec::new(),
        }];
        descriptor.stimulus_sources = true;
        descriptor
    }
}

impl HostPlugin for PrototypePlugin {
    fn descriptor(&self) -> PluginDescriptor {
        Self::descriptor()
    }

    /// One session around the host callback surface, offering the hooks, the
    /// echo provider and the shutdown that lets it finish.
    fn start(
        &self,
        context: HostContext,
        _settings: Map<String, Value>,
    ) -> impl Future<Output = Result<SessionExports, RpcError>> + Send {
        println!("prototype plugin stdout noise during start");
        let session = Arc::new(PrototypeSession { host: context });
        std::future::ready(Ok(SessionExports::new()
            .with_extension(Arc::clone(&session))
            .with_model_provider(Arc::clone(&session))
            .with_shutdown(session)))
    }
}

/// What one started session holds: the host it reaches, and nothing the host
/// would have to take back when the session ends.
struct PrototypeSession {
    host: HostContext,
}

impl PrototypeSession {
    /// The host this session was handed.
    fn host(&self) -> &HostContext {
        &self.host
    }
}

impl std::fmt::Debug for PrototypeSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrototypeSession").finish_non_exhaustive()
    }
}

impl SessionControl for PrototypeSession {
    async fn shutdown(&self) -> Result<(), RpcError> {
        println!("prototype plugin stdout noise during shutdown");
        Ok(())
    }
}

impl Extension for PrototypeSession {
    async fn before_tool(&self, input: BeforeToolInput) -> Result<BeforeToolVerdict, RpcError> {
        println!("prototype plugin stdout noise during before_tool");
        let host = self.host();
        let previous = host.storage_get("tool_checks").await?;
        let count = previous.as_ref().and_then(Value::as_u64).unwrap_or(0);
        drop(
            host.storage_compare_and_set(
                "tool_checks",
                previous,
                Some(json!(count + 1)),
                DataClass::Settings,
            )
            .await,
        );

        if input.call.tool_name() == "forbidden" {
            return Ok(BeforeToolVerdict::Deny {
                reason: "denied by external remoc plugin".to_owned(),
            });
        }
        Ok(BeforeToolVerdict::Allow)
    }

    async fn before_turn(&self, _input: BeforeTurnInput) -> Result<PromptContribution, RpcError> {
        let host = self.host();
        let timezone = host.host_timezone().await?;
        let note = host
            .storage_get("prefix_note")
            .await?
            .and_then(|value| value.as_str().map(str::to_owned));
        Ok(PromptContribution {
            static_prefix: note,
            dynamic_tail: Some(format!("tz={timezone}")),
        })
    }

    async fn invoke_action(&self, action: String, params: Value) -> Result<Value, ActionRpcError> {
        let host = self.host();
        match action.as_str() {
            "kv.cas" => {
                let key = params
                    .get("key")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ActionError::invalid("key", "key is required"))?;
                let value = params.get("value").cloned().unwrap_or(Value::Null);
                let applied = host
                    .storage_compare_and_set(key, None, Some(value), DataClass::Settings)
                    .await?;
                let stored = host.storage_get(key).await?;
                let data_dir = host
                    .data_dir()
                    .map(|path| path.to_string_lossy().into_owned());
                Ok(json!({
                    "applied": applied,
                    "stored": stored,
                    "data_dir": data_dir,
                    "erase_generation": host.erase_generation()?,
                }))
            }
            "index.roundtrip" => {
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("猫と散歩した記録");
                host.index_put(IndexDocument {
                    id: "doc-1".to_owned(),
                    companion_id: None,
                    data_class: DataClass::Conversation,
                    text: text.to_owned(),
                    metadata: json!({ "source": "ext" }),
                    embedding: None,
                    embedding_space_id: None,
                })
                .await?;
                let hits = host
                    .index_search(IndexQuery {
                        text: Some("散歩".to_owned()),
                        limit: 5,
                        ..IndexQuery::default()
                    })
                    .await?;
                Ok(json!({ "hits": hits }))
            }
            "error.not_found" => {
                Err(ActionError::not_found("requested prototype item does not exist").into())
            }
            "stimulus.emit" => {
                host.emit_stimulus(Stimulus {
                    id: "stim-ext-1".to_owned(),
                    kind: StimulusKind::PluginEvent,
                    urgency: Urgency::Queue,
                    source_client_id: None,
                    target_companion_id: None,
                    text: Some("hello from external plugin".to_owned()),
                    attachments: Vec::new(),
                    blob_ids: Vec::new(),
                    local_only: false,
                    expires_at: None,
                    metadata: BTreeMap::new(),
                })
                .await?;
                Ok(json!({ "emitted": true }))
            }
            "erase.generation" => Ok(json!({ "generation": host.erase_generation()? })),
            other => {
                Err(ActionError::invalid("action", format!("unknown action `{other}`")).into())
            }
        }
    }
}

impl ModelProvider for PrototypeSession {
    async fn list_models(
        &self,
        _connection: ProviderConnectionConfig,
    ) -> Result<Vec<ProviderModelInfo>, ProviderRpcError> {
        Ok(vec![ProviderModelInfo {
            id: "proto-v1".to_owned(),
            label: "Prototype Model".to_owned(),
            modalities: vec![Modality::Language],
            context_length: Some(32_768),
            max_output_tokens: Some(4_096),
            supports_images: false,
            supports_tools: true,
        }])
    }

    async fn probe(
        &self,
        _connection: ProviderConnectionConfig,
    ) -> Result<ProviderProbeResult, ProviderRpcError> {
        Ok(ProviderProbeResult {
            reachable: true,
            detail: Some("prototype ready".to_owned()),
            models: Vec::new(),
        })
    }

    async fn language(
        &self,
        _connection: ProviderConnectionConfig,
        _request: LanguageRequest,
        delta_tx: Option<DeltaSender>,
    ) -> Result<LanguageResponse, ProviderRpcError> {
        const CHUNKS: [&str; 3] = ["こん", "にち", "は！"];
        if let Some(delta_tx) = delta_tx {
            for chunk in CHUNKS {
                drop(delta_tx.send(chunk.to_owned()).await);
            }
        }
        Ok(LanguageResponse {
            message: AssistantMessage::new(vec![AssistantContent::text("こんにちは！")]),
            usage: Some(TokenUsage {
                input_tokens: 12,
                cached_input_tokens: 4,
                output_tokens: 6,
                cost_usd: None,
                cost_is_estimate: false,
            }),
            finish_reason: Some(FinishReason::Stop),
        })
    }

    /// Speech to text that answers with what it was given: the PCM streams in
    /// over its own channel, so a recording far past one wire item still
    /// arrives whole.
    async fn stt(
        &self,
        _connection: ProviderConnectionConfig,
        meta: SttMeta,
        pcm_s16le: BinaryReceiver,
    ) -> Result<SttResponse, ProviderRpcError> {
        let pcm = recv_bytes(pcm_s16le, MAX_AUDIO_BYTES).await?;
        Ok(SttResponse {
            text: format!("{} bytes at {} Hz", pcm.len(), meta.sample_rate),
            duration_seconds: pcm.len() as f64 / 2.0 / f64::from(meta.sample_rate),
        })
    }

    /// Text to speech that echoes the text as PCM, for the binary round trip.
    async fn tts(
        &self,
        _connection: ProviderConnectionConfig,
        request: TtsRequest,
    ) -> Result<TtsAudio, ProviderRpcError> {
        Ok(TtsAudio {
            pcm_s16le: send_bytes(Bytes::copy_from_slice(request.text.as_bytes())),
            sample_rate: 24_000,
            characters: request.text.chars().count() as u64,
        })
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    println!("prototype plugin starting up with stdout noise");
    let bad_abi = std::env::args().any(|arg| arg == "--bad-abi");
    let plugin = Arc::new(PrototypePlugin);
    if bad_abi {
        serve_from_env_with_abi(plugin, ABI_VERSION.saturating_add(99)).await
    } else {
        serve_from_env(plugin).await
    }
}
