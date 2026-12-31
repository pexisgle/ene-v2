//! The callback surface one plugin gets from the kernel: its own KV area, its
//! own half of the hybrid search index, its companion's history, the model
//! router, and the weak handle a stimulus is raised through.

use crate::{
    Kernel, KernelInner,
    models::{LanguageCall, ModelRouter, SLOT_DECISION},
    resident::clock::now_iso8601,
};
use ene_domain::{id::PluginId, safety::Stimulus};
use ene_plugin_abi::{
    descriptor::DataClass,
    host::{BoxFuture, HostContext, IndexDocument, IndexHit, IndexQuery},
    model::{EmbeddingRequest, EmbeddingResponse, LanguageRequest, LanguageResponse},
};
use ene_store::{
    CoreStore, SettingsStore,
    plugin_index::{PluginIndexDoc, PluginIndexQuery},
    plugin_kv::{DATA_CLASS_CONVERSATION, DATA_CLASS_SETTINGS},
};
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

/// The way a plugin context reaches the running kernel, held weakly: a plugin
/// that keeps its context keeps no cycle.
#[derive(Clone, Debug, Default)]
pub struct StimulusHandle {
    kernel: Arc<OnceLock<Weak<KernelInner>>>,
}

impl StimulusHandle {
    /// Points the handle at the kernel that just started. Nothing else sets it,
    /// so the first call is the only one that takes.
    pub(crate) fn attach(&self, kernel: &Arc<KernelInner>) {
        drop(self.kernel.set(Arc::downgrade(kernel)));
    }

    /// The kernel, while it still runs.
    fn kernel(&self) -> Option<Kernel> {
        self.kernel
            .get()
            .and_then(Weak::upgrade)
            .map(Kernel::from_inner)
    }

    /// Whether the handle was pointed at a kernel yet.
    pub fn is_attached(&self) -> bool {
        self.kernel.get().is_some()
    }
}

/// The kernel's count of conversation erasures, shared with every plugin
/// context. A hook reads it before it starts and again right before it writes: a
/// value that moved means the history the write describes is gone.
#[derive(Clone, Debug, Default)]
pub struct EraseGeneration(Arc<AtomicU64>);

impl EraseGeneration {
    /// Moves the count on, as one erasure of conversation data does.
    pub fn bump(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }

    /// The count now.
    #[must_use]
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

/// What one plugin context is built from: the host's own state, shared by every
/// plugin rather than copied into each context.
#[derive(Clone, Debug)]
pub struct KernelEnvironment {
    pub store: CoreStore,
    pub settings: SettingsStore,
    pub router: Arc<ModelRouter>,
    pub stimuli: StimulusHandle,
    pub erasures: EraseGeneration,
}

/// The callback surface one plugin gets: its own KV area, its own half of the
/// hybrid search index, its companion's history and the model router.
pub struct KernelHostContext {
    environment: KernelEnvironment,
    plugin_id: PluginId,
    data_dir: Option<PathBuf>,
}

impl std::fmt::Debug for KernelHostContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KernelHostContext")
            .field("plugin_id", &self.plugin_id)
            .field("data_dir", &self.data_dir)
            .field("stimuli", &self.environment.stimuli.is_attached())
            .field("erase_generation", &self.environment.erasures.get())
            .finish_non_exhaustive()
    }
}

impl KernelHostContext {
    /// The context of one plugin.
    pub fn new(environment: KernelEnvironment, plugin_id: PluginId) -> Self {
        let data_dir = environment.store.plugin_data_dir(&plugin_id);
        Self {
            environment,
            plugin_id,
            data_dir,
        }
    }
}

fn data_class_name(data_class: DataClass) -> &'static str {
    match data_class {
        DataClass::Conversation => DATA_CLASS_CONVERSATION,
        DataClass::Settings => DATA_CLASS_SETTINGS,
    }
}

/// The data class one stored name means; anything unknown is treated as
/// conversation, so an erasure forgets rather than keeps it.
fn data_class_of(name: &str) -> DataClass {
    match name {
        DATA_CLASS_SETTINGS => DataClass::Settings,
        _ => DataClass::Conversation,
    }
}

impl HostContext for KernelHostContext {
    fn storage_get(&self, key: &str) -> BoxFuture<'_, anyhow::Result<Option<Value>>> {
        let key = key.to_owned();
        Box::pin(async move {
            let entry = self.environment.store.kv_get(&self.plugin_id, &key).await?;
            match entry {
                Some(entry) => Ok(Some(serde_json::from_str(&entry.value_json)?)),
                None => Ok(None),
            }
        })
    }

    fn storage_set(
        &self,
        key: &str,
        value: Value,
        data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        let key = key.to_owned();
        Box::pin(async move {
            let json = serde_json::to_string(&value)?;
            self.environment
                .store
                .kv_set(
                    &self.plugin_id,
                    &key,
                    data_class_name(data_class),
                    &json,
                    &now_iso8601(),
                )
                .await?;
            Ok(())
        })
    }

    fn storage_delete(&self, key: &str) -> BoxFuture<'_, anyhow::Result<()>> {
        let key = key.to_owned();
        Box::pin(async move {
            self.environment
                .store
                .kv_delete(&self.plugin_id, &key)
                .await?;
            Ok(())
        })
    }

    /// One compare and set over the plugin's own KV area, done by the store in
    /// a single writer transaction, so two writers that compared against the
    /// same value cannot both apply.
    fn storage_compare_and_set(
        &self,
        key: &str,
        expected: Option<Value>,
        new: Option<Value>,
        data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<bool>> {
        let key = key.to_owned();
        Box::pin(async move {
            let expected = expected.as_ref().map(serde_json::to_string).transpose()?;
            let new = new
                .as_ref()
                .map(|value| {
                    Ok::<_, serde_json::Error>((
                        data_class_name(data_class),
                        serde_json::to_string(value)?,
                    ))
                })
                .transpose()?;
            let applied = self
                .environment
                .store
                .kv_compare_and_set(
                    &self.plugin_id,
                    &key,
                    expected.as_deref(),
                    new.as_ref()
                        .map(|(data_class, value)| (*data_class, value.as_str())),
                    &now_iso8601(),
                )
                .await?;
            Ok(applied)
        })
    }

    fn storage_list(&self, prefix: Option<&str>) -> BoxFuture<'_, anyhow::Result<Vec<String>>> {
        let prefix = prefix.map(str::to_owned);
        Box::pin(async move {
            let entries = self
                .environment
                .store
                .kv_list(&self.plugin_id, prefix.as_deref())
                .await?;
            Ok(entries.into_iter().map(|entry| entry.key).collect())
        })
    }

    fn model_language(
        &self,
        request: LanguageRequest,
        sink: Option<Arc<dyn ene_plugin_abi::host::LanguageDeltaSink>>,
    ) -> BoxFuture<'_, anyhow::Result<LanguageResponse>> {
        Box::pin(async move {
            let slot = if request.model.trim().is_empty() {
                SLOT_DECISION.to_owned()
            } else {
                request.model.clone()
            };
            let call = LanguageCall {
                slot: &slot,
                // The companion the plugin named, so its own model overrides
                // and its usage row apply; a plugin that names none is the
                // host's own call.
                companion_id: request.companion_id.as_ref(),
                messages: request.messages,
                tools: request.tools,
                tool_choice: request.tool_choice,
                output_schema: request.output_schema.clone(),
                reasoning: request.reasoning,
                max_tokens: request.max_tokens,
                temperature: request.temperature,
                priority: request.priority,
                local_only: request.local_only,
                cache_prefix_end: request.cache_prefix_end,
                sink,
            };
            let cancel = CancellationToken::new();
            self.environment
                .router
                .language(call, &cancel)
                .await
                .map_err(anyhow::Error::new)
        })
    }

    fn model_embedding(
        &self,
        request: EmbeddingRequest,
    ) -> BoxFuture<'_, anyhow::Result<EmbeddingResponse>> {
        Box::pin(async move {
            let slot = if request.model.trim().is_empty() {
                "embedding".to_owned()
            } else {
                request.model.clone()
            };
            let cancel = CancellationToken::new();
            self.environment
                .router
                .embedding(
                    crate::models::EmbeddingCall {
                        slot: &slot,
                        companion_id: None,
                        // `request.model` names the slot, never a model.
                        model: "",
                        input: request.input,
                        purpose: request.purpose,
                        priority: request.priority,
                        local_only: false,
                    },
                    &cancel,
                )
                .await
                .map_err(anyhow::Error::new)
        })
    }

    /// A plugin may only raise the kinds the host leaves to plugins: a schedule
    /// coming due, or an event of its own. It must also have declared itself a
    /// stimulus source, and the person left it on.
    fn emit_stimulus(&self, stimulus: Stimulus) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            if !stimulus.kind.plugin_emittable() {
                return Err(anyhow::anyhow!(
                    "a plugin may not emit {:?}: only the host raises that kind",
                    stimulus.kind
                ));
            }
            let kernel = self.environment.stimuli.kernel().ok_or_else(|| {
                anyhow::anyhow!("the kernel is not running, so it takes no stimulus")
            })?;
            if !kernel.declares_stimulus_sources(&self.plugin_id) {
                return Err(anyhow::anyhow!(
                    "{} did not declare `stimulus_sources`, so it may not raise a stimulus",
                    self.plugin_id
                ));
            }
            kernel
                .emit_plugin_stimulus(&self.plugin_id, stimulus)
                .await
                .map_err(anyhow::Error::new)
        })
    }

    /// The IANA timezone the person's day is counted in, read from the saved
    /// host settings: a schedule or quiet hours means nothing without it.
    fn host_timezone(&self) -> BoxFuture<'_, anyhow::Result<String>> {
        Box::pin(async move { Ok(crate::settings::load(&self.environment.settings).timezone) })
    }

    /// How many times conversation data has been erased, so a hook that started
    /// before an erase can tell its work is about a history that is gone.
    fn erase_generation(&self) -> u64 {
        self.environment.erasures.get()
    }

    fn index_put<'a>(&'a self, document: IndexDocument) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let doc = PluginIndexDoc {
                id: document.id,
                companion_id: document.companion_id,
                data_class: data_class_name(document.data_class).to_owned(),
                text: document.text,
                metadata_json: serde_json::to_string(&document.metadata)?,
                embedding: document.embedding,
                embedding_space_id: document.embedding_space_id,
            };
            self.environment
                .store
                .put_plugin_index(&self.plugin_id, &doc, &now_iso8601())
                .await?;
            Ok(())
        })
    }

    fn index_get<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<IndexDocument>>> {
        Box::pin(async move {
            let doc = self
                .environment
                .store
                .get_plugin_index(&self.plugin_id, id)
                .await?;
            doc.map(index_document).transpose()
        })
    }

    fn index_delete<'a>(&'a self, id: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.environment
                .store
                .delete_plugin_index(&self.plugin_id, id)
                .await?;
            Ok(())
        })
    }

    fn index_search<'a>(
        &'a self,
        query: IndexQuery,
    ) -> BoxFuture<'a, anyhow::Result<Vec<IndexHit>>> {
        Box::pin(async move {
            let limit = u32::try_from(query.limit).unwrap_or(u32::MAX).max(1);
            let hits = self
                .environment
                .store
                .search_plugin_index(
                    &self.plugin_id,
                    &PluginIndexQuery {
                        text: query.text,
                        embedding: query.embedding,
                        embedding_space_id: query.embedding_space_id,
                        companion_id: query.companion_id,
                        include_shared: query.include_shared,
                        data_class: None,
                        limit,
                        offset: query.offset,
                    },
                )
                .await?;
            hits.into_iter()
                .map(|hit| {
                    Ok(IndexHit {
                        id: hit.id,
                        companion_id: hit.companion_id,
                        text: hit.text,
                        metadata: serde_json::from_str(&hit.metadata_json)?,
                        score: hit.score as f32,
                    })
                })
                .collect()
        })
    }

    fn data_dir(&self) -> Option<&std::path::Path> {
        self.data_dir.as_deref()
    }
}

/// One stored document as a plugin reads it back.
fn index_document(doc: PluginIndexDoc) -> anyhow::Result<IndexDocument> {
    Ok(IndexDocument {
        id: doc.id,
        companion_id: doc.companion_id,
        data_class: data_class_of(&doc.data_class),
        text: doc.text,
        metadata: serde_json::from_str(&doc.metadata_json)?,
        embedding: doc.embedding,
        embedding_space_id: doc.embedding_space_id,
    })
}
