//! Provider connections, model assignments, the pure slot resolver, and the
//! four-modality router that calls the provider plugin a connection names.
//!
//! Assignments and connections are stored as `records` rows, so the store
//! stays a pure database and every rule about a slot lives here.

use crate::{
    clock::{now_iso8601, today},
    error::{KernelError, KernelResult},
    plugins::PluginRegistry,
};
use ene_domain::{
    id::{BlobId, CompanionId, ConnectionId, validate_slug},
    types::{EmbeddingPurpose, Modality, ModelPriority},
};
use ene_plugin_abi::{
    descriptor::ModelSlotDecl,
    host::{
        BlobData, BlobReader, BoxFuture, HostPlugin, LanguageDeltaSink, ModelProvider,
        ProviderProbeResult,
    },
    model::{
        Effort, EmbeddingRequest, EmbeddingResponse, LanguageRequest, LanguageResponse, Message,
        ProviderConnectionConfig, ProviderError, ProviderErrorKind, ProviderModelInfo, SttRequest,
        SttResponse, TokenUsage, ToolChoice, TtsRequest, TtsResponse, UserContent,
        blob_reference_id, image_media_type,
    },
};
use ene_store::{
    CoreStore,
    credentials::SecretStore,
    records::RecordReplacement,
    usage::{UsageIncrement, UsageRow},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// The `records` kind of one provider connection.
pub const KIND_CONNECTION: &str = "connection";
/// The `records` kind of one model assignment.
pub const KIND_MODEL_ASSIGNMENT: &str = "model_assignment";

/// The adapter id a local runtime declares.
pub const LOCAL_ADAPTER: &str = "local";
/// The host-wide Decision Model slot.
pub const SLOT_DECISION: &str = "decision";
/// The default slot of the language modality.
pub const SLOT_LANGUAGE: &str = "language";
/// The slot the core sliding summary uses.
pub const SLOT_SUMMARY: &str = "summary";

/// The companion a host-wide call is counted under when no companion asked.
pub fn host_companion() -> CompanionId {
    CompanionId::from("host")
}

/// The host's blob store as the kernel needs it: reading a reference, and
/// keeping alive the blobs a companion's dialogue still names past their TTL.
///
/// Only [`Kernel`](crate::Kernel) holds one of these; plugins are handed the
/// read-only [`BlobReader`] side.
pub trait BlobKeeper: BlobReader {
    /// Replaces the blobs kept for one companion: the set is exactly
    /// `blob_ids`, so calling it twice with the same set changes nothing.
    fn keep_for<'a>(
        &'a self,
        companion_id: &'a CompanionId,
        blob_ids: BTreeSet<BlobId>,
    ) -> BoxFuture<'a, anyhow::Result<()>>;
}

/// One provider connection as stored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredConnection {
    pub id: ConnectionId,
    /// The provider type the owning plugin declares.
    pub adapter: String,
    pub label: String,
    #[serde(default)]
    pub endpoint: Option<String>,
    /// The secret-store account the API key lives under, never the key.
    #[serde(default)]
    pub secret_slot: Option<String>,
    #[serde(default)]
    pub settings: Map<String, Value>,
    /// A display hint; routing recomputes locality from the adapter and the
    /// endpoint so a stored flag can never send a `local_only` call to a cloud.
    #[serde(default)]
    pub is_local: bool,
}

/// One model assignment as stored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredModelAssignment {
    /// The slot this assignment fills, e.g. `language` or `approval.decision`.
    pub slot: String,
    /// The companion the assignment overrides for, when it is an override.
    #[serde(default)]
    pub companion_id: Option<CompanionId>,
    pub connection_id: ConnectionId,
    pub model_id: String,
    #[serde(default)]
    pub settings: Map<String, Value>,
}

impl StoredModelAssignment {
    /// The `records` id of this assignment.
    pub fn key(&self) -> String {
        match &self.companion_id {
            Some(companion) => format!("{companion}:{}", self.slot),
            None => self.slot.clone(),
        }
    }
}

/// Whether a connection stays on this machine: only the `local` adapter or a
/// loopback endpoint counts, so a cloud connection can never be mistaken for one.
pub fn is_local_connection(connection: &StoredConnection) -> bool {
    connection.adapter == LOCAL_ADAPTER
        || connection
            .endpoint
            .as_deref()
            .is_some_and(|endpoint| endpoint_host(endpoint).is_some_and(is_loopback_host))
}

/// The host of one endpoint or base URL.
fn endpoint_host(endpoint: &str) -> Option<&str> {
    let rest = endpoint
        .split_once("://")
        .map_or(endpoint, |(_, after_scheme)| after_scheme);
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    if let Some(bracketed) = authority.strip_prefix('[') {
        return Some(bracketed.split(']').next().unwrap_or(bracketed));
    }
    Some(match authority.matches(':').count() {
        0 => authority,
        1 => authority.split(':').next().unwrap_or(authority),
        // A bare IPv6 address keeps its colons.
        _ => authority,
    })
}

/// Whether a host name is this machine.
fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// The slot a modality falls back to when nothing else is assigned.
pub fn modality_default_slot(modality: Modality) -> &'static str {
    match modality {
        Modality::Language => SLOT_LANGUAGE,
        Modality::Embedding => "embedding",
        Modality::Stt => "stt",
        Modality::Tts => "tts",
    }
}

/// What one model call asks for.
#[derive(Clone, Debug)]
pub struct SlotRequest<'a> {
    pub slot: &'a str,
    pub companion_id: Option<&'a CompanionId>,
    pub modality: Modality,
    pub local_only: bool,
    /// When true, skip assignments that explicitly declare `supports_images: false`.
    pub requires_images: bool,
}

/// What the resolver may choose from.
#[derive(Clone, Debug)]
pub struct ModelCatalog<'a> {
    pub connections: &'a [StoredConnection],
    pub assignments: &'a [StoredModelAssignment],
    /// The slots plugins declare, with their fallback chains.
    pub slots: &'a [ModelSlotDecl],
}

/// The model one slot resolved to.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedModel {
    /// The slot that actually answered, after following the chain.
    pub slot: String,
    pub connection: StoredConnection,
    pub model_id: String,
    /// The assignment's own settings.
    pub settings: Map<String, Value>,
    pub modality: Modality,
}

/// Resolves one slot: companion override, then host slot, down the declared
/// fallback chain, ending at the modality's default. A `local_only` request
/// skips every non-local connection and never falls back to a cloud model.
pub fn resolve_model_slot(
    catalog: &ModelCatalog<'_>,
    request: &SlotRequest<'_>,
) -> KernelResult<ResolvedModel> {
    resolve_model_candidates(catalog, request)?
        .into_iter()
        .next()
        .ok_or_else(|| unavailable_error(request))
}

/// Resolves every eligible model along the slot's fallback chain in priority
/// order, deduplicated by `(connection_id, model_id)`.
pub fn resolve_model_candidates(
    catalog: &ModelCatalog<'_>,
    request: &SlotRequest<'_>,
) -> KernelResult<Vec<ResolvedModel>> {
    if request.slot.trim().is_empty() {
        return Err(KernelError::invalid("slot", "a slot name is required"));
    }
    let mut resolved = Vec::new();
    let mut seen: BTreeSet<(ConnectionId, String)> = BTreeSet::new();
    for slot in slot_chain(catalog.slots, request.slot, request.modality) {
        for candidate in candidates(catalog, &slot, request.companion_id) {
            let Some(connection) = catalog
                .connections
                .iter()
                .find(|connection| connection.id == candidate.connection_id)
            else {
                continue;
            };
            if request.local_only && !is_local_connection(connection) {
                continue;
            }
            if request.requires_images
                && candidate.settings.get("supports_images") == Some(&Value::Bool(false))
            {
                continue;
            }
            if seen.insert((connection.id.clone(), candidate.model_id.clone())) {
                resolved.push(ResolvedModel {
                    slot: slot.clone(),
                    connection: connection.clone(),
                    model_id: candidate.model_id.clone(),
                    settings: candidate.settings.clone(),
                    modality: request.modality,
                });
            }
        }
    }
    if resolved.is_empty() {
        return Err(unavailable_error(request));
    }
    Ok(resolved)
}

fn unavailable_error(request: &SlotRequest<'_>) -> KernelError {
    if request.local_only {
        KernelError::unavailable("no local model available")
    } else if request.requires_images {
        KernelError::unsupported_input(format!(
            "no image-capable model is assigned for the `{}` slot",
            request.slot
        ))
    } else {
        KernelError::unavailable(format!(
            "no model is assigned to the `{}` slot",
            request.slot
        ))
    }
}

/// Whether any user message carries an image part.
fn messages_have_images(messages: &[Message]) -> bool {
    messages.iter().any(|message| match message {
        Message::User { content } => content
            .iter()
            .any(|part| matches!(part, UserContent::Image(_))),
        _ => false,
    })
}

/// Whether one slot is assigned outright, without following its fallbacks.
pub fn is_slot_configured(
    catalog: &ModelCatalog<'_>,
    slot: &str,
    companion_id: Option<&CompanionId>,
) -> bool {
    candidates(catalog, slot, companion_id)
        .iter()
        .any(|candidate| {
            catalog
                .connections
                .iter()
                .any(|connection| connection.id == candidate.connection_id)
        })
}

/// The assignments a slot may use: the companion's override first, then the
/// host's own.
fn candidates<'a>(
    catalog: &'a ModelCatalog<'_>,
    slot: &str,
    companion_id: Option<&CompanionId>,
) -> Vec<&'a StoredModelAssignment> {
    let mut found = Vec::new();
    if let Some(companion) = companion_id {
        found.extend(
            catalog
                .assignments
                .iter()
                .filter(|assignment| assignment.slot == slot)
                .filter(|assignment| assignment.companion_id.as_ref() == Some(companion)),
        );
    }
    found.extend(
        catalog
            .assignments
            .iter()
            .filter(|assignment| assignment.slot == slot)
            .filter(|assignment| assignment.companion_id.is_none()),
    );
    found
}

/// The slots to try, in order, ending at the modality's default. A cycle in
/// the declared fallbacks stops the walk instead of hanging.
fn slot_chain(slots: &[ModelSlotDecl], slot: &str, modality: Modality) -> Vec<String> {
    let default = modality_default_slot(modality);
    let mut chain: Vec<String> = Vec::new();
    let mut current = Some(slot.to_owned());
    while let Some(id) = current {
        if chain.iter().any(|seen| seen == &id) {
            break;
        }
        let declared = slots
            .iter()
            .find(|declaration| declaration.id == id)
            .and_then(|declaration| declaration.fallback.clone());
        let built_in = (modality == Modality::Language)
            .then(|| built_in_fallback(&id))
            .flatten()
            .map(str::to_owned);
        let next = declared
            .or(built_in)
            .or_else(|| (id != default).then(|| default.to_owned()));
        chain.push(id);
        current = next;
    }
    chain
}

/// The fallback each core and plugin slot is documented to follow.
fn built_in_fallback(slot: &str) -> Option<&'static str> {
    match slot {
        SLOT_DECISION => Some(SLOT_LANGUAGE),
        SLOT_SUMMARY | "memory.reflection" => Some(SLOT_LANGUAGE),
        "approval.decision" | "attention.triage" => Some(SLOT_DECISION),
        "work.light" | "work.deep" => Some("work.standard"),
        "work.standard" => Some(SLOT_LANGUAGE),
        _ => None,
    }
}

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
    pub sink: Option<Arc<dyn LanguageDeltaSink>>,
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
    /// A router over one store, one secret store, the plugin registry that
    /// provides the connections' adapters, and the host's blob store when it
    /// has one.
    pub fn new(
        store: CoreStore,
        secrets: SecretStore,
        plugins: Arc<PluginRegistry>,
        blobs: Option<Arc<dyn BlobReader>>,
    ) -> Self {
        Self {
            store,
            secrets,
            plugins,
            blobs,
            gate: PriorityGate::default(),
        }
    }

    /// Every connection and assignment the resolver reads.
    pub async fn catalog(
        &self,
    ) -> KernelResult<(Vec<StoredConnection>, Vec<StoredModelAssignment>)> {
        let connections = self
            .store
            .list_records::<StoredConnection>(KIND_CONNECTION)
            .await?
            .into_iter()
            .map(|record| record.value)
            .collect();
        let assignments = self
            .store
            .list_records::<StoredModelAssignment>(KIND_MODEL_ASSIGNMENT)
            .await?
            .into_iter()
            .map(|record| record.value)
            .collect();
        Ok((connections, assignments))
    }

    /// Resolves one slot against what is stored now.
    pub async fn resolve(&self, request: &SlotRequest<'_>) -> KernelResult<ResolvedModel> {
        let (connections, assignments) = self.catalog().await?;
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
        let (connections, assignments) = self.catalog().await?;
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
        let (connections, assignments) = self.catalog().await?;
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

    /// One language call on the slot's connection, streamed to `sink`.
    pub async fn language(
        &self,
        call: LanguageCall<'_>,
        cancel: &CancellationToken,
    ) -> KernelResult<LanguageResponse> {
        Ok(self.language_with(call, cancel).await?.1)
    }

    /// One language call, answering the connection and model that served it so
    /// the caller can record which provider produced the reply.
    ///
    /// When the request carries images and a candidate fails with
    /// `UnsupportedInput`, the next candidate in the fallback chain is tried.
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
            let plugin = self.provider(&resolved.connection.adapter, Modality::Language)?;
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
                result = provider.language(&connection, request, call.sink.clone()) => result,
                () = cancel.cancelled() => {
                    return Err(KernelError::timeout("the language call was cancelled"));
                }
            };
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
        let resolved = self
            .resolve(&SlotRequest {
                slot: call.slot,
                companion_id: call.companion_id,
                modality: Modality::Embedding,
                local_only: call.local_only,
                requires_images: false,
            })
            .await?;
        let plugin = self.provider(&resolved.connection.adapter, Modality::Embedding)?;
        let provider = provider_of(&plugin, &resolved.connection.adapter)?;
        let connection = self.connection_config(&resolved.connection).await;
        let request = EmbeddingRequest {
            model: if call.model.is_empty() {
                resolved.model_id.clone()
            } else {
                call.model.to_owned()
            },
            input: call.input,
            purpose: call.purpose,
            priority: call.priority,
            local_only: call.local_only,
        };
        let response = tokio::select! {
            result = provider.embedding(&connection, request) => {
                result.map_err(|error| refused(&resolved.connection.adapter, &error))?
            }
            () = cancel.cancelled() => {
                return Err(KernelError::timeout("the embedding call was cancelled"));
            }
        };
        self.record(
            &resolved,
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
        let resolved = self
            .resolve(&SlotRequest {
                slot,
                companion_id,
                modality: Modality::Stt,
                local_only: false,
                requires_images: false,
            })
            .await?;
        let plugin = self.provider(&resolved.connection.adapter, Modality::Stt)?;
        let provider = provider_of(&plugin, &resolved.connection.adapter)?;
        let connection = self.connection_config(&resolved.connection).await;
        let response = tokio::select! {
            result = provider.stt(&connection, request) => {
                result.map_err(|error| refused(&resolved.connection.adapter, &error))?
            }
            () = cancel.cancelled() => {
                return Err(KernelError::timeout("the speech-to-text call was cancelled"));
            }
        };
        let counts = Counts {
            audio_seconds: response.duration_seconds,
            ..Counts::default()
        };
        self.record(&resolved, companion_id, counts).await;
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
        let resolved = self
            .resolve(&SlotRequest {
                slot,
                companion_id,
                modality: Modality::Tts,
                local_only: false,
                requires_images: false,
            })
            .await?;
        let plugin = self.provider(&resolved.connection.adapter, Modality::Tts)?;
        let provider = provider_of(&plugin, &resolved.connection.adapter)?;
        let connection = self.connection_config(&resolved.connection).await;
        let response = tokio::select! {
            result = provider.tts(&connection, request) => {
                result.map_err(|error| refused(&resolved.connection.adapter, &error))?
            }
            () = cancel.cancelled() => {
                return Err(KernelError::timeout("the text-to-speech call was cancelled"));
            }
        };
        let counts = Counts {
            tts_characters: response.characters,
            ..Counts::default()
        };
        self.record(&resolved, companion_id, counts).await;
        Ok(response)
    }

    /// Replaces every blob reference in `messages` with the bytes the provider
    /// reads, and a reference whose blob is gone with the text that says so: a
    /// provider never sees a reference, and a lost image does not cost the call.
    ///
    /// Each blob is read once however many parts name it. Nothing here logs a
    /// blob id beside what the message says.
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
                        blob.bytes.clone(),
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
        let connection = self.connection(connection_id).await?;
        let plugin = self
            .plugins
            .provider_for(&connection.adapter)
            .ok_or_else(|| missing_provider(&connection.adapter))?;
        let provider = provider_of(&plugin, &connection.adapter)?;
        let config = self.connection_config(&connection).await;
        provider
            .list_models(&config)
            .await
            .map_err(|error| refused(&connection.adapter, &error))
    }

    /// Whether one connection answers, and what it offers.
    pub async fn probe(&self, connection_id: &ConnectionId) -> KernelResult<ProviderProbeResult> {
        let connection = self.connection(connection_id).await?;
        let plugin = self
            .plugins
            .provider_for(&connection.adapter)
            .ok_or_else(|| missing_provider(&connection.adapter))?;
        let provider = provider_of(&plugin, &connection.adapter)?;
        let config = self.connection_config(&connection).await;
        provider
            .probe(&config)
            .await
            .map_err(|error| refused(&connection.adapter, &error))
    }

    /// One stored connection.
    pub async fn connection(&self, connection_id: &ConnectionId) -> KernelResult<StoredConnection> {
        self.store
            .get_record::<StoredConnection>(KIND_CONNECTION, connection_id.as_str())
            .await?
            .map(|record| record.value)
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

    fn provider(&self, adapter: &str, modality: Modality) -> KernelResult<Arc<dyn HostPlugin>> {
        self.plugins
            .provider(adapter, modality)
            .ok_or_else(|| missing_provider(adapter))
    }

    async fn record(
        &self,
        resolved: &ResolvedModel,
        companion_id: Option<&CompanionId>,
        counts: Counts,
    ) {
        let increment = UsageIncrement {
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

/// The output ceiling of one reply when the caller names none: a quarter of
/// the assignment's `context_length`, capped at 4096 tokens. A quarter keeps
/// the answer well inside the window it must share with the prompt, and the
/// cap keeps a huge window from turning into an unbounded reply. A missing or
/// unusable `context_length` falls back to 32768.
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
fn provider_of<'a>(
    plugin: &'a Arc<dyn HostPlugin>,
    adapter: &str,
) -> KernelResult<&'a dyn ModelProvider> {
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

/// Every stored connection, in id order.
pub async fn list_connections(store: &CoreStore) -> KernelResult<Vec<StoredConnection>> {
    Ok(store
        .list_records::<StoredConnection>(KIND_CONNECTION)
        .await?
        .into_iter()
        .map(|record| record.value)
        .collect())
}

/// Writes one connection, keeping its secret in the secret store.
///
/// `secret` is `None` to leave the saved key alone, `Some("")` to remove it and
/// anything else to replace it: the person never sees the key again, so saving
/// a name or an address must not cost them the key.
pub async fn put_connection(
    store: &CoreStore,
    secrets: &SecretStore,
    connection: &StoredConnection,
    secret: Option<&str>,
    expected_revision: u64,
) -> KernelResult<u64> {
    validate_slug(connection.id.as_str())
        .map_err(|error| KernelError::invalid("id", error.to_string()))?;
    if connection.adapter.trim().is_empty() {
        return Err(KernelError::invalid(
            "adapter",
            "a connection needs the provider adapter it speaks",
        ));
    }
    let saved_slot = store
        .get_record::<StoredConnection>(KIND_CONNECTION, connection.id.as_str())
        .await?
        .and_then(|record| record.value.secret_slot);
    let removed = secret == Some("");
    let mut connection = connection.clone();
    connection.secret_slot = if removed {
        None
    } else {
        connection.secret_slot.or_else(|| saved_slot.clone())
    };
    let revision = store
        .put_record(
            KIND_CONNECTION,
            connection.id.as_str(),
            expected_revision,
            &connection,
            &now_iso8601(),
        )
        .await?;
    if removed {
        if let Some(slot) = saved_slot.as_deref() {
            secrets.delete(slot).await?;
        }
    } else if let (Some(slot), Some(secret)) = (connection.secret_slot.as_deref(), secret) {
        secrets.set(slot, Some(secret)).await?;
    }
    Ok(revision)
}

/// Removes one connection and its secret.
pub async fn delete_connection(
    store: &CoreStore,
    secrets: &SecretStore,
    connection_id: &ConnectionId,
) -> KernelResult<()> {
    let stored = store
        .get_record::<StoredConnection>(KIND_CONNECTION, connection_id.as_str())
        .await?;
    if let Some(slot) = stored
        .as_ref()
        .and_then(|record| record.value.secret_slot.as_deref())
    {
        secrets.delete(slot).await?;
    }
    store
        .delete_record(KIND_CONNECTION, connection_id.as_str())
        .await?;
    Ok(())
}

/// Every stored model assignment, in record id order.
pub async fn list_model_assignments(store: &CoreStore) -> KernelResult<Vec<StoredModelAssignment>> {
    Ok(store
        .list_records::<StoredModelAssignment>(KIND_MODEL_ASSIGNMENT)
        .await?
        .into_iter()
        .map(|record| record.value)
        .collect())
}

/// Replaces the assignments with exactly `assignments`, each paired with the
/// revision it was edited from.
///
/// The whole set moves in one transaction, so one stale revision refuses the
/// save as `changed_elsewhere` and changes nothing. A stored per-companion override is never named by
/// this call — the settings route only ever saves host-wide slots — so it is
/// kept rather than deleted as an edit the saver could not have seen.
pub async fn put_model_assignments(
    store: &CoreStore,
    assignments: &[(StoredModelAssignment, u64)],
) -> KernelResult<()> {
    let connections = list_connections(store).await?;
    for (assignment, _) in assignments {
        if assignment.slot.trim().is_empty() {
            return Err(KernelError::invalid("slot", "an assignment needs a slot"));
        }
        if assignment.model_id.trim().is_empty() {
            return Err(KernelError::invalid(
                "model_id",
                format!("the `{}` slot needs a model", assignment.slot),
            ));
        }
        if !connections
            .iter()
            .any(|connection| connection.id == assignment.connection_id)
        {
            return Err(KernelError::not_found(format!(
                "connection {}",
                assignment.connection_id
            )));
        }
    }
    let entries = assignments
        .iter()
        .map(|(assignment, revision)| RecordReplacement {
            id: assignment.key(),
            expected_revision: *revision,
            value: assignment.clone(),
        })
        .collect();
    store
        .replace_records(KIND_MODEL_ASSIGNMENT, entries, &now_iso8601(), |_, body| {
            // Only a host-wide row may be deleted unnamed; an override the
            // save cannot name stays, and a row that does not decode is kept
            // rather than guessed at.
            serde_json::from_str::<StoredModelAssignment>(body)
                .is_ok_and(|stored| stored.companion_id.is_none())
        })
        .await?;
    Ok(())
}

/// The daily usage rows in one day range.
pub async fn query_usage(
    store: &CoreStore,
    from_day: Option<&str>,
    to_day: Option<&str>,
) -> KernelResult<Vec<UsageRow>> {
    Ok(store.query_usage(from_day, to_day).await?)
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

    fn connection(id: &str, adapter: &str, endpoint: Option<&str>) -> StoredConnection {
        StoredConnection {
            id: ConnectionId::from(id),
            adapter: adapter.to_owned(),
            label: id.to_owned(),
            endpoint: endpoint.map(str::to_owned),
            secret_slot: None,
            settings: Map::new(),
            is_local: false,
        }
    }

    fn assignment(slot: &str, connection_id: &str, model: &str) -> StoredModelAssignment {
        StoredModelAssignment {
            slot: slot.to_owned(),
            companion_id: None,
            connection_id: ConnectionId::from(connection_id),
            model_id: model.to_owned(),
            settings: Map::new(),
        }
    }

    fn resolve(
        connections: &[StoredConnection],
        assignments: &[StoredModelAssignment],
        slots: &[ModelSlotDecl],
        slot: &str,
        local_only: bool,
    ) -> KernelResult<ResolvedModel> {
        resolve_model_slot(
            &ModelCatalog {
                connections,
                assignments,
                slots,
            },
            &SlotRequest {
                slot,
                companion_id: None,
                modality: Modality::Language,
                local_only,
                requires_images: false,
            },
        )
    }

    #[test]
    fn a_declared_fallback_chain_is_followed_in_order() {
        let connections = vec![
            connection("cloud", "openai", Some("https://api.example.com")),
            connection("decision", "openai", Some("https://api.example.com")),
            connection("local", "local", Some("http://127.0.0.1:8080")),
        ];
        let assignments = vec![
            assignment("language", "local", "small"),
            assignment("decision", "decision", "fast"),
        ];
        let slots = vec![ModelSlotDecl {
            id: "approval.decision".to_owned(),
            modality: Modality::Language,
            fallback: Some(SLOT_DECISION.to_owned()),
            companion_overridable: false,
        }];
        let resolved = resolve(
            &connections,
            &assignments,
            &slots,
            "approval.decision",
            false,
        )
        .expect("the chain reaches decision");
        assert_eq!(resolved.slot, SLOT_DECISION);
        assert_eq!(resolved.model_id, "fast");

        let resolved = resolve(&connections, &assignments, &slots, "language", false)
            .expect("language is assigned");
        assert_eq!(resolved.slot, SLOT_LANGUAGE);
        assert_eq!(resolved.model_id, "small");
    }

    #[test]
    fn a_built_in_chain_is_followed_without_a_declaration() {
        let connections = vec![connection("local", "local", None)];
        let assignments = vec![assignment("language", "local", "small")];
        for slot in [
            "approval.decision",
            "attention.triage",
            SLOT_DECISION,
            SLOT_SUMMARY,
            "work.deep",
        ] {
            let resolved = resolve(&connections, &assignments, &[], slot, false)
                .expect("every documented chain ends at language");
            assert_eq!(resolved.slot, SLOT_LANGUAGE, "{slot}");
        }
    }

    #[test]
    fn a_companion_override_wins_over_the_host_slot() {
        let connections = vec![
            connection("host", "openai", Some("https://api.example.com")),
            connection("special", "local", None),
        ];
        let mut overridden = assignment("language", "special", "companion-model");
        overridden.companion_id = Some(CompanionId::from("ene"));
        let assignments = vec![assignment("language", "host", "host-model"), overridden];
        let resolved = resolve_model_slot(
            &ModelCatalog {
                connections: &connections,
                assignments: &assignments,
                slots: &[],
            },
            &SlotRequest {
                slot: "language",
                companion_id: Some(&CompanionId::from("ene")),
                modality: Modality::Language,
                local_only: false,
                requires_images: false,
            },
        )
        .expect("the override answers first");
        assert_eq!(resolved.model_id, "companion-model");

        let unresolved = resolve_model_slot(
            &ModelCatalog {
                connections: &connections,
                assignments: &assignments,
                slots: &[],
            },
            &SlotRequest {
                slot: "language",
                companion_id: Some(&CompanionId::from("other")),
                modality: Modality::Language,
                local_only: false,
                requires_images: false,
            },
        )
        .expect("another companion takes the host slot");
        assert_eq!(unresolved.model_id, "host-model");
    }

    #[test]
    fn local_only_never_reaches_a_cloud_connection() {
        let connections = vec![
            connection("cloud", "openai", Some("https://api.example.com")),
            connection("lan", "openai-compatible", Some("http://192.168.1.9:8080")),
            connection(
                "loopback",
                "openai-compatible",
                Some("http://127.0.0.1:11434"),
            ),
        ];
        let assignments = vec![
            assignment("language", "cloud", "gpt"),
            assignment(SLOT_DECISION, "lan", "self-hosted"),
        ];
        let error = resolve(&connections, &assignments, &[], SLOT_DECISION, true)
            .expect_err("a LAN host is not this machine");
        assert_eq!(error.reason, ene_domain::types::ErrorReason::Unavailable);
        assert!(error.message.contains("no local model available"));

        let assignments = vec![
            assignment("language", "cloud", "gpt"),
            assignment(SLOT_DECISION, "loopback", "self-hosted"),
        ];
        let resolved = resolve(&connections, &assignments, &[], SLOT_DECISION, true)
            .expect("loopback is local");
        assert_eq!(resolved.connection.id, ConnectionId::from("loopback"));
    }

    #[test]
    fn a_cycle_in_the_declared_fallbacks_stops_the_walk() {
        let slots = vec![
            ModelSlotDecl {
                id: "a".to_owned(),
                modality: Modality::Language,
                fallback: Some("b".to_owned()),
                companion_overridable: false,
            },
            ModelSlotDecl {
                id: "b".to_owned(),
                modality: Modality::Language,
                fallback: Some("a".to_owned()),
                companion_overridable: false,
            },
        ];
        let error = resolve(&[], &[], &slots, "a", false).expect_err("nothing is assigned");
        assert_eq!(error.reason, ene_domain::types::ErrorReason::Unavailable);
        assert_eq!(slot_chain(&slots, "a", Modality::Language), vec!["a", "b"]);
    }

    #[test]
    fn locality_is_read_from_the_adapter_and_the_endpoint() {
        assert!(is_local_connection(&connection("a", "local", None)));
        assert!(is_local_connection(&connection(
            "b",
            "openai-compatible",
            Some("http://localhost:8080/v1")
        )));
        assert!(is_local_connection(&connection(
            "c",
            "openai-compatible",
            Some("127.0.0.1:11434")
        )));
        assert!(is_local_connection(&connection(
            "d",
            "openai-compatible",
            Some("http://[::1]:9000")
        )));
        assert!(!is_local_connection(&connection(
            "e",
            "openai",
            Some("https://api.example.com")
        )));
        assert!(!is_local_connection(&connection("f", "openai", None)));
        assert!(!is_local_connection(&connection(
            "g",
            "openai-compatible",
            Some("http://localhost.evil.example")
        )));
        assert!(!is_local_connection(&connection(
            "h",
            "openai-compatible",
            Some("http://127.0.0.1.evil.example")
        )));
    }

    #[test]
    fn an_assignment_key_scopes_a_companion_override() {
        let mut overridden = assignment("language", "c", "m");
        assert_eq!(overridden.key(), "language");
        overridden.companion_id = Some(CompanionId::from("ene"));
        assert_eq!(overridden.key(), "ene:language");
    }

    #[test]
    fn an_empty_slot_name_is_refused() {
        let error = resolve(&[], &[], &[], " ", false).expect_err("no slot");
        assert_eq!(error.field.as_deref(), Some("slot"));
    }

    #[test]
    fn a_configured_slot_is_told_apart_from_a_fallback() {
        let connections = vec![connection("local", "local", None)];
        let assignments = vec![assignment("language", "local", "small")];
        let catalog = ModelCatalog {
            connections: &connections,
            assignments: &assignments,
            slots: &[],
        };
        assert!(!is_slot_configured(&catalog, SLOT_SUMMARY, None));
        assert!(is_slot_configured(&catalog, "language", None));

        let orphan = vec![assignment(SLOT_SUMMARY, "gone", "small")];
        let catalog = ModelCatalog {
            connections: &connections,
            assignments: &orphan,
            slots: &[],
        };
        assert!(
            !is_slot_configured(&catalog, SLOT_SUMMARY, None),
            "an assignment to a deleted connection is not configured"
        );
    }

    #[test]
    fn image_requests_skip_models_marked_non_vision() {
        let connections = vec![
            connection("fast", "openai", Some("https://api.example.com")),
            connection("main", "openai", Some("https://api.example.com")),
        ];
        let mut text_only = assignment(SLOT_DECISION, "fast", "text-small");
        text_only
            .settings
            .insert("supports_images".to_owned(), Value::Bool(false));
        let assignments = vec![text_only, assignment(SLOT_LANGUAGE, "main", "vision-main")];
        let catalog = ModelCatalog {
            connections: &connections,
            assignments: &assignments,
            slots: &[],
        };
        let resolved = resolve_model_slot(
            &catalog,
            &SlotRequest {
                slot: SLOT_DECISION,
                companion_id: None,
                modality: Modality::Language,
                local_only: false,
                requires_images: true,
            },
        )
        .expect("falls back to vision-capable language model");
        assert_eq!(resolved.model_id, "vision-main");
        assert_eq!(resolved.slot, SLOT_LANGUAGE);
    }
}
