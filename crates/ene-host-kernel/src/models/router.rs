//! The four-modality router: one call on a slot goes to the provider plugin the
//! resolved connection names, wait-gated so the person talking always wins,
//! and counted into the daily usage rows.

use super::{
    resolve::{
        ModelCatalog, ResolvedModel, SlotRequest, StoredConnection, StoredModelAssignment,
        is_slot_configured, messages_have_images, resolve_model_candidates, resolve_model_slot,
    },
    storage::{host_companion, list_connections, list_model_assignments, stored_connection_from},
};
use crate::{
    error::{KernelError, KernelResult},
    plugins::PluginRegistry,
    resident::clock::today,
};
use ene_domain::{
    id::{BlobId, CompanionId, ConnectionId},
    types::{EmbeddingPurpose, Modality, ModelPriority},
};
use ene_plugin_abi::{
    host::{
        BlobData, BlobReader, DeltaSender, MAX_AUDIO_BYTES, ModelProvider, ModelProviderClient,
        PluginHandle, ProviderProbeResult, ProviderRpcError, WireCodec, send_bytes,
    },
    model::{
        Effort, EmbeddingRequest, EmbeddingResponse, LanguageRequest, LanguageResponse, Message,
        ProviderConnectionConfig, ProviderError, ProviderErrorKind, ProviderModelInfo, SttRequest,
        SttResponse, TokenUsage, ToolChoice, TtsRequest, TtsResponse, UserContent,
        blob_reference_id, image_media_type,
    },
};
use ene_store::{CoreStore, SettingsStore, credentials::SecretStore, usage::UsageRow};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// What one call consumed, for the daily usage counters.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Counts {
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
    audio_seconds: f64,
    tts_characters: u64,
    /// The cost the provider reported for the call, when it reported one.
    cost_usd: Option<f64>,
    /// Whether that cost is an estimate rather than a billed amount.
    cost_is_estimate: bool,
    /// The provider returned no usage, so the call is counted as unknown
    /// rather than guessed.
    unknown: bool,
}

impl Counts {
    fn from_tokens(usage: Option<&TokenUsage>) -> Self {
        match usage {
            Some(usage) => Self {
                input_tokens: usage.input_tokens,
                cached_input_tokens: usage.cached_input_tokens,
                output_tokens: usage.output_tokens,
                cost_usd: usage.cost_usd,
                cost_is_estimate: usage.cost_is_estimate,
                unknown: false,
                ..Self::default()
            },
            None => Self {
                unknown: true,
                ..Self::default()
            },
        }
    }
}

/// One language call.
pub struct LanguageCall<'a> {
    pub slot: &'a str,
    pub companion_id: Option<&'a CompanionId>,
    pub messages: Vec<Message>,
    pub tools: Vec<ene_domain::types::ToolDef>,
    /// Kept next to `tools`: asking for no tool call never means dropping the
    /// tool list, so the cached prefix holds.
    pub tool_choice: ToolChoice,
    /// The JSON Schema the answer must match, when the caller needs one.
    pub output_schema: Option<Value>,
    /// How deep the model should reason; `None` leaves the provider default.
    pub reasoning: Option<Effort>,
    pub max_tokens: Option<u32>,
    /// How freely the model should answer; `None` leaves the provider default.
    pub temperature: Option<f32>,
    pub priority: ModelPriority,
    pub local_only: bool,
    pub cache_prefix_end: Option<usize>,
    /// The channel the provider streams the answer's text deltas into, when the
    /// caller shows them as they arrive.
    pub delta_tx: Option<DeltaSender>,
}

impl std::fmt::Debug for LanguageCall<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LanguageCall")
            .field("slot", &self.slot)
            .field("companion_id", &self.companion_id)
            .field("messages", &self.messages.len())
            .field("tools", &self.tools.len())
            .field("tool_choice", &self.tool_choice)
            .field("output_schema", &self.output_schema.is_some())
            .field("reasoning", &self.reasoning)
            .field("temperature", &self.temperature)
            .field("priority", &self.priority)
            .field("local_only", &self.local_only)
            .finish()
    }
}

/// One embedding call.
#[derive(Debug)]
pub struct EmbeddingCall<'a> {
    pub slot: &'a str,
    pub companion_id: Option<&'a CompanionId>,
    /// The model the caller named, or empty to use the assignment's own.
    pub model: &'a str,
    pub input: Vec<String>,
    pub purpose: EmbeddingPurpose,
    pub priority: ModelPriority,
    pub local_only: bool,
}

/// The four-modality model router.
pub struct ModelRouter {
    store: CoreStore,
    settings: SettingsStore,
    secrets: SecretStore,
    plugins: Arc<PluginRegistry>,
    /// The host's blob store, so a provider can read the bytes of a message's
    /// image by id. `None` when the host keeps none.
    blobs: Option<Arc<dyn BlobReader>>,
    gate: PriorityGate,
}

impl std::fmt::Debug for ModelRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelRouter")
            .field("blobs", &self.blobs.is_some())
            .finish_non_exhaustive()
    }
}

impl ModelRouter {
    /// A router over one store, one settings store, one secret store, the
    /// plugin registry that provides the connections' adapters, and the host's
    /// blob store when it has one.
    pub fn new(
        store: CoreStore,
        settings: SettingsStore,
        secrets: SecretStore,
        plugins: Arc<PluginRegistry>,
        blobs: Option<Arc<dyn BlobReader>>,
    ) -> Self {
        Self {
            store,
            settings,
            secrets,
            plugins,
            blobs,
            gate: PriorityGate::default(),
        }
    }

    /// Every connection and assignment the resolver reads.
    pub fn catalog(&self) -> (Vec<StoredConnection>, Vec<StoredModelAssignment>) {
        (
            list_connections(&self.settings),
            list_model_assignments(&self.settings),
        )
    }

    /// Resolves one slot against what is stored now.
    pub async fn resolve(&self, request: &SlotRequest<'_>) -> KernelResult<ResolvedModel> {
        let (connections, assignments) = self.catalog();
        let slots = self.plugins.model_slot_declarations();
        resolve_model_slot(
            &ModelCatalog {
                connections: &connections,
                assignments: &assignments,
                slots: &slots,
            },
            request,
        )
    }

    /// Whether one slot is assigned outright, without following its fallbacks.
    pub async fn is_slot_configured(
        &self,
        slot: &str,
        companion_id: Option<&CompanionId>,
    ) -> KernelResult<bool> {
        let (connections, assignments) = self.catalog();
        Ok(is_slot_configured(
            &ModelCatalog {
                connections: &connections,
                assignments: &assignments,
                slots: &[],
            },
            slot,
            companion_id,
        ))
    }

    /// Resolves every eligible model for `request` against what is stored now.
    pub async fn resolve_candidates(
        &self,
        request: &SlotRequest<'_>,
    ) -> KernelResult<Vec<ResolvedModel>> {
        let (connections, assignments) = self.catalog();
        let slots = self.plugins.model_slot_declarations();
        resolve_model_candidates(
            &ModelCatalog {
                connections: &connections,
                assignments: &assignments,
                slots: &slots,
            },
            request,
        )
    }

    /// Resolves the model one slot would answer with now, without calling it.
    pub async fn resolve_slot(
        &self,
        slot: &str,
        companion_id: Option<&CompanionId>,
        modality: Modality,
        local_only: bool,
    ) -> KernelResult<ResolvedModel> {
        self.resolve(&SlotRequest {
            slot,
            companion_id,
            modality,
            local_only,
            requires_images: false,
        })
        .await
    }

    /// One language call on the slot's connection, streamed to its deltas.
    pub async fn language(
        &self,
        call: LanguageCall<'_>,
        cancel: &CancellationToken,
    ) -> KernelResult<LanguageResponse> {
        Ok(self.language_with(call, cancel).await?.1)
    }

    /// One language call, answering the connection and model that served it. When
    /// the request carries images and a candidate fails with `UnsupportedInput`,
    /// the next candidate in the fallback chain is tried.
    pub async fn language_with(
        &self,
        call: LanguageCall<'_>,
        cancel: &CancellationToken,
    ) -> KernelResult<(ResolvedModel, LanguageResponse)> {
        let requires_images = messages_have_images(&call.messages);
        let candidates = self
            .resolve_candidates(&SlotRequest {
                slot: call.slot,
                companion_id: call.companion_id,
                modality: Modality::Language,
                local_only: call.local_only,
                requires_images,
            })
            .await?;
        let mut messages = call.messages;
        // The one place a reference becomes bytes: after the slot is known and
        // right before the provider reads them, so no provider ever sees one.
        self.with_image_bytes(&mut messages).await;
        let last_index = candidates.len().saturating_sub(1);
        let _yielding = self.gate.enter(call.priority).await;
        for (index, resolved) in candidates.into_iter().enumerate() {
            let plugin = self.provider(&resolved.connection.adapter, Some(Modality::Language))?;
            let provider = provider_of(&plugin, &resolved.connection.adapter)?;
            let connection = self.connection_config(&resolved.connection).await;
            let request = LanguageRequest {
                model: resolved.model_id.clone(),
                messages: messages.clone(),
                tools: call.tools.clone(),
                tool_choice: call.tool_choice.clone(),
                output_schema: call.output_schema.clone(),
                reasoning: call.reasoning,
                // A caller that names no ceiling gets one derived from the
                // assignment, so the saved settings reach the call.
                max_tokens: call
                    .max_tokens
                    .or_else(|| Some(reply_ceiling(&resolved.settings))),
                temperature: call.temperature,
                priority: call.priority,
                local_only: call.local_only,
                cache_prefix_end: call.cache_prefix_end,
                companion_id: call.companion_id.cloned(),
            };
            let result = tokio::select! {
                result = provider.language(connection, request, call.delta_tx.clone()) => result,
                () = cancel.cancelled() => {
                    return Err(KernelError::timeout("the language call was cancelled"));
                }
            };
            let result = result.map_err(ProviderRpcError::into_provider_error);
            match result {
                Ok(response) => {
                    self.record(
                        &resolved,
                        call.companion_id,
                        Counts::from_tokens(response.usage.as_ref()),
                    )
                    .await;
                    return Ok((resolved, response));
                }
                Err(error)
                    if requires_images
                        && index < last_index
                        && error.kind == ProviderErrorKind::UnsupportedInput =>
                {
                    tracing::info!(
                        slot = %resolved.slot,
                        model = %resolved.model_id,
                        "image input rejected; falling back to next candidate in chain"
                    );
                }
                Err(error) => return Err(refused(&resolved.connection.adapter, &error)),
            }
        }
        Err(KernelError::unavailable(format!(
            "no model is assigned to the `{}` slot",
            call.slot
        )))
    }

    /// One embedding call.
    pub async fn embedding(
        &self,
        call: EmbeddingCall<'_>,
        cancel: &CancellationToken,
    ) -> KernelResult<EmbeddingResponse> {
        let slot = SlotRequest {
            slot: call.slot,
            companion_id: call.companion_id,
            modality: Modality::Embedding,
            local_only: call.local_only,
            requires_images: false,
        };
        let serving = self.serving(&slot).await?;
        let model = if call.model.is_empty() {
            serving.resolved.model_id.clone()
        } else {
            call.model.to_owned()
        };
        let request = EmbeddingRequest {
            model,
            input: call.input,
            purpose: call.purpose,
            priority: call.priority,
            local_only: call.local_only,
        };
        let provider = serving.provider()?;
        let embedding = provider.embedding(serving.connection.clone(), request);
        let response = answer(&serving, "embedding", cancel, async move {
            embedding
                .await
                .map_err(ProviderRpcError::into_provider_error)
        })
        .await?;
        self.record(
            &serving.resolved,
            call.companion_id,
            Counts::from_tokens(response.usage.as_ref()),
        )
        .await;
        Ok(response)
    }

    /// One speech-to-text call.
    pub async fn stt(
        &self,
        slot: &str,
        companion_id: Option<&CompanionId>,
        request: SttRequest,
        cancel: &CancellationToken,
    ) -> KernelResult<SttResponse> {
        let slot = SlotRequest {
            slot,
            companion_id,
            modality: Modality::Stt,
            local_only: false,
            requires_images: false,
        };
        let serving = self.serving(&slot).await?;
        let provider = serving.provider()?;
        // The recording streams in on its own channel: a real utterance is far
        // past one wire item.
        let (meta, pcm_s16le) = request.into_parts();
        // Boxed: the call carries the audio channel, and a boxed future keeps the
        // caller's own frame small.
        let transcript =
            Box::pin(provider.stt(serving.connection.clone(), meta, send_bytes(pcm_s16le)));
        let response = answer(&serving, "speech-to-text", cancel, async move {
            transcript
                .await
                .map_err(ProviderRpcError::into_provider_error)
        })
        .await?;
        let counts = Counts {
            audio_seconds: response.duration_seconds,
            ..Counts::default()
        };
        self.record(&serving.resolved, companion_id, counts).await;
        Ok(response)
    }

    /// One text-to-speech call.
    pub async fn tts(
        &self,
        slot: &str,
        companion_id: Option<&CompanionId>,
        request: TtsRequest,
        cancel: &CancellationToken,
    ) -> KernelResult<TtsResponse> {
        let slot = SlotRequest {
            slot,
            companion_id,
            modality: Modality::Tts,
            local_only: false,
            requires_images: false,
        };
        let serving = self.serving(&slot).await?;
        let provider = serving.provider()?;
        let speech = provider.tts(serving.connection.clone(), request);
        // The answer streams back the same way, under the ceiling the host
        // holds for one reply — and inside the answered future, so cancelling
        // the call stops the stream read as well as the provider call.
        let response = answer(&serving, "text-to-speech", cancel, async move {
            let audio = speech
                .await
                .map_err(ProviderRpcError::into_provider_error)?;
            audio
                .into_response(MAX_AUDIO_BYTES)
                .await
                .map_err(|error| ProviderRpcError::from(error).into_provider_error())
        })
        .await?;
        let counts = Counts {
            tts_characters: response.characters,
            ..Counts::default()
        };
        self.record(&serving.resolved, companion_id, counts).await;
        Ok(response)
    }

    /// Replaces every blob reference in `messages` with the bytes the provider
    /// reads, and a reference whose blob is gone with the text that says so: a
    /// lost image does not cost the call. Each blob is read once however many
    /// parts name it.
    async fn with_image_bytes(&self, messages: &mut [Message]) {
        let mut read: BTreeMap<BlobId, Option<BlobData>> = BTreeMap::new();
        for message in messages.iter_mut() {
            let Message::User { content } = message else {
                continue;
            };
            for part in content.iter_mut() {
                let Some(blob_id) = blob_reference_id(part) else {
                    continue;
                };
                if !read.contains_key(&blob_id) {
                    let blob = match self.blobs.as_ref() {
                        Some(blobs) => match blobs.read_blob(&blob_id).await {
                            Ok(blob) => Some(blob),
                            Err(error) => {
                                tracing::debug!(%error, "an image this turn names is gone");
                                None
                            }
                        },
                        None => None,
                    };
                    read.insert(blob_id.clone(), blob);
                }
                *part = match read.get(&blob_id) {
                    Some(Some(blob)) => UserContent::image_raw(
                        blob.bytes.to_vec(),
                        image_media_type(&blob.media_type),
                        None,
                    ),
                    _ => UserContent::text(EXPIRED_IMAGE),
                };
            }
        }
    }

    /// The models one connection offers.
    pub async fn list_models(
        &self,
        connection_id: &ConnectionId,
    ) -> KernelResult<Vec<ProviderModelInfo>> {
        let connection = self.connection(connection_id)?;
        let plugin = self
            .plugins
            .provider(&connection.adapter, None)
            .ok_or_else(|| missing_provider(&connection.adapter))?;
        let provider = provider_of(&plugin, &connection.adapter)?;
        let config = self.connection_config(&connection).await;
        provider
            .list_models(config)
            .await
            .map_err(|error| refused(&connection.adapter, &error.into_provider_error()))
    }

    /// Whether one connection answers, and what it offers.
    pub async fn probe(&self, connection_id: &ConnectionId) -> KernelResult<ProviderProbeResult> {
        let connection = self.connection(connection_id)?;
        let plugin = self
            .plugins
            .provider(&connection.adapter, None)
            .ok_or_else(|| missing_provider(&connection.adapter))?;
        let provider = provider_of(&plugin, &connection.adapter)?;
        let config = self.connection_config(&connection).await;
        provider
            .probe(config)
            .await
            .map_err(|error| refused(&connection.adapter, &error.into_provider_error()))
    }

    /// One stored connection.
    pub fn connection(&self, connection_id: &ConnectionId) -> KernelResult<StoredConnection> {
        self.settings
            .get_connection(connection_id)
            .map(|record| stored_connection_from(connection_id.clone(), record.value))
            .ok_or_else(|| KernelError::not_found(format!("connection {connection_id}")))
    }

    /// The provider configuration a plugin is handed, with the secret filled in
    /// at call time. The secret never travels in a record or a log line.
    async fn connection_config(&self, connection: &StoredConnection) -> ProviderConnectionConfig {
        ProviderConnectionConfig {
            connection_id: connection.id.clone(),
            adapter: connection.adapter.clone(),
            endpoint: connection.endpoint.clone(),
            api_key: self.secret(connection).await,
            settings: connection.settings.clone(),
        }
    }

    async fn secret(&self, connection: &StoredConnection) -> Option<String> {
        let slot = connection.secret_slot.as_deref()?;
        match self.secrets.get(slot).await {
            Ok(secret) => Some(secret),
            Err(error) => {
                tracing::debug!(%error, connection = %connection.id, "the connection secret is not readable");
                None
            }
        }
    }

    fn provider(
        &self,
        adapter: &str,
        modality: Option<Modality>,
    ) -> KernelResult<Arc<PluginHandle>> {
        self.plugins
            .provider(adapter, modality)
            .ok_or_else(|| missing_provider(adapter))
    }

    /// The model one slot resolves to now, with the plugin and the
    /// configuration that serve it.
    async fn serving(&self, slot: &SlotRequest<'_>) -> KernelResult<Serving> {
        let resolved = self.resolve(slot).await?;
        let plugin = self.provider(&resolved.connection.adapter, Some(slot.modality))?;
        let connection = self.connection_config(&resolved.connection).await;
        Ok(Serving {
            resolved,
            plugin,
            connection,
        })
    }

    async fn record(
        &self,
        resolved: &ResolvedModel,
        companion_id: Option<&CompanionId>,
        counts: Counts,
    ) {
        let increment = UsageRow {
            day: today(),
            slot: resolved.slot.clone(),
            companion_id: companion_id.cloned().unwrap_or_else(host_companion),
            connection_id: resolved.connection.id.clone(),
            model_id: resolved.model_id.clone(),
            modality: resolved.modality,
            calls: 1,
            unknown_calls: u64::from(counts.unknown),
            input_tokens: counts.input_tokens,
            cached_input_tokens: counts.cached_input_tokens,
            output_tokens: counts.output_tokens,
            audio_seconds: counts.audio_seconds,
            tts_characters: counts.tts_characters,
            cost_usd: counts.cost_usd,
            cost_is_estimate: counts.cost_is_estimate,
        };
        if let Err(error) = self.store.record_usage(&increment).await {
            // A lost counter must never cost the person their reply.
            tracing::warn!(%error, slot = %resolved.slot, "the usage counter was not written");
        }
    }
}

/// What the model is told in place of an image the host no longer holds.
const EXPIRED_IMAGE: &str = "（画像は期限切れのため、もう見られません）";

/// One resolved slot with the plugin and the configuration that serve it.
struct Serving {
    resolved: ResolvedModel,
    plugin: Arc<PluginHandle>,
    connection: ProviderConnectionConfig,
}

impl Serving {
    /// The provider contract of the serving plugin.
    fn provider(&self) -> KernelResult<ModelProviderClient<WireCodec>> {
        provider_of(&self.plugin, &self.resolved.connection.adapter)
    }
}

/// One provider call, refused with the typed reason the provider gave, or
/// stopped with the turn.
async fn answer<T>(
    serving: &Serving,
    what: &str,
    cancel: &CancellationToken,
    call: impl std::future::Future<Output = Result<T, ProviderError>>,
) -> KernelResult<T> {
    tokio::select! {
        result = call => result.map_err(|error| refused(&serving.resolved.connection.adapter, &error)),
        () = cancel.cancelled() => Err(KernelError::timeout(format!("the {what} call was cancelled"))),
    }
}

/// The output ceiling of one reply when the caller names none: a quarter of the
/// assignment's `context_length`, capped at 4096 tokens. A missing or unusable
/// `context_length` falls back to 32768.
fn reply_ceiling(settings: &Map<String, Value>) -> u32 {
    let context_length = match settings.get("context_length").and_then(Value::as_u64) {
        Some(length) if length >= 4 => length,
        _ => 32_768,
    };
    let context = u32::try_from(context_length).unwrap_or(u32::MAX);
    (context / 4).min(4_096)
}

/// The provider contract of one plugin, refused as a missing provider when the
/// plugin declares an adapter but offers no provider.
fn provider_of(
    plugin: &Arc<PluginHandle>,
    adapter: &str,
) -> KernelResult<ModelProviderClient<WireCodec>> {
    plugin
        .model_provider()
        .ok_or_else(|| missing_provider(adapter))
}

/// The refusal of a provider, typed by the kind it answered with so a client
/// tells a rejected key from a full context window.
fn refused(adapter: &str, error: &ProviderError) -> KernelError {
    let message = format!("the `{adapter}` provider failed: {}", error.message);
    match error.kind {
        ProviderErrorKind::Auth => KernelError::provider_auth(message),
        ProviderErrorKind::RateLimited => KernelError::rate_limited(match error.retry_after_ms {
            Some(wait) => format!("{message}, retry after {wait} ms"),
            None => message,
        }),
        ProviderErrorKind::ContextOverflow => KernelError::context_overflow(message),
        ProviderErrorKind::UnsupportedInput => KernelError::unsupported_input(message),
        ProviderErrorKind::Unreachable => KernelError::unavailable(message),
        ProviderErrorKind::Other => {
            // The message is already scrubbed of the key and the body.
            tracing::warn!(kind = ?error.kind, %message, "a provider call failed without a known kind");
            KernelError::unavailable(message)
        }
    }
}

/// The refusal of a missing provider plugin.
fn missing_provider(adapter: &str) -> KernelError {
    KernelError::unavailable(format!("no enabled plugin offers the provider `{adapter}`"))
}

/// One provider call waits while the person is talking, so the single local
/// model serves the conversation first.
#[derive(Debug, Default)]
struct PriorityGate {
    interactive: AtomicUsize,
    released: Notify,
}

impl PriorityGate {
    async fn enter(&self, priority: ModelPriority) -> Option<InteractiveGuard<'_>> {
        if priority == ModelPriority::Interactive {
            self.interactive.fetch_add(1, Ordering::SeqCst);
            return Some(InteractiveGuard { gate: self });
        }
        loop {
            // Listen before looking: a release between the look and the wait
            // would otherwise be missed, and this call would wait for good.
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if self.interactive.load(Ordering::SeqCst) == 0 {
                return None;
            }
            released.await;
        }
    }
}

/// Keeps one interactive call counted while it runs.
#[derive(Debug)]
struct InteractiveGuard<'a> {
    gate: &'a PriorityGate,
}

impl Drop for InteractiveGuard<'_> {
    fn drop(&mut self) {
        if self.gate.interactive.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.gate.released.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_background_call_never_misses_the_release() {
        // The release used to slip between the look and the wait, which left
        // the background call waiting for good.
        for _ in 0..2_000 {
            let gate = Arc::new(PriorityGate::default());
            let held = gate.enter(ModelPriority::Interactive).await;
            let waiting = tokio::spawn({
                let gate = gate.clone();
                async move { gate.enter(ModelPriority::Background).await.is_none() }
            });
            tokio::task::yield_now().await;
            drop(held);
            let entered = tokio::time::timeout(std::time::Duration::from_secs(5), waiting).await;
            assert!(matches!(entered, Ok(Ok(true))), "{entered:?}");
        }
    }
}
