//! The plugin registry and the safety invariants the kernel enforces over the
//! hook chain.
//!
//! Enabled-ness and the declared `critical` hooks live in the `records` table,
//! so a plugin that fails to load still blocks the tool calls it protects. The
//! invariants are:
//!
//! 1. Veto: the strictest `before_tool` verdict of the chain wins, and one
//!    `Deny` is final.
//! 2. Fail-closed: an enabled `critical` hook that is missing, tripped, failing
//!    or slow refuses the call; an advisory one only logs.
//! 3. `FrozenCall`: hooks see the call the kernel will run, never a copy they
//!    could rewrite.
//! 4. `on_stimulus`: only a `StimulusPatch` is applied, so `kind`, `source` and
//!    `local_only` cannot be forged and `urgency` can never be raised. A kind the
//!    host alone may raise is never dropped: a `Drop` for it is logged and the
//!    stimulus continues, so a plugin bug cannot delete what the person said.
//! 5. `head_pinned` tools are external-free, approved by the person and never
//!    screened by `before_tool`, so no confirmation can park the head. The
//!    kernel still refuses any other tool the head asks for.

use crate::{
    Kernel, KernelInner,
    clock::now_iso8601,
    error::{KernelError, KernelResult},
    models::{LanguageCall, ModelRouter, SLOT_DECISION},
};
use ene_domain::{
    id::{BlobId, CompanionId, PluginId},
    safety::{
        Answerer, ApprovalAnswer, FrozenCall, InteractionChoice, Stimulus, StimulusKind,
        ToolApprovalContext,
    },
    settings::{keep_secrets, merge_secrets, split_secrets, validate_settings},
    types::{LocalizedText, Modality, Risk, ToolDef, ToolExposure},
};
use ene_plugin_abi::{
    actions::ActionError,
    descriptor::{DataClass, HookEvent, HookSubscription, ModelSlotDecl, PluginDescriptor},
    hooks::{
        AfterToolInput, AskRequest, BeforeToolInput, BeforeToolVerdict, BeforeTurnInput,
        OnCompactInput, OnCompanionDeletedInput, OnHistoryErasedInput, OnStimulusInput,
        OnStimulusOutput, PromptContribution, ToolCallOutput,
    },
    host::{
        BlobData, BlobReader, BoxFuture, Extension, HistorySearchHit, HostContext, HostPlugin,
        IndexDocument, IndexHit, IndexQuery, PluginToolCall,
    },
    model::{EmbeddingRequest, EmbeddingResponse, LanguageRequest, LanguageResponse},
};
use ene_store::{
    CoreStore,
    credentials::SecretStore,
    plugin_index::{PluginIndexDoc, PluginIndexQuery},
    plugin_kv::{DATA_CLASS_CONVERSATION, DATA_CLASS_SETTINGS},
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// The `records` kind of one plugin's saved state.
pub const KIND_PLUGIN_STATE: &str = "plugin_state";

/// How long one `POST /v1/plugins/{id}/action` action may take: a person is
/// waiting on the screen that asked for it.
const ACTION_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether a plugin is answering.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginHealth {
    Healthy,
    /// The circuit breaker stopped restarting it.
    Tripped {
        reason: String,
    },
}

/// What one plugin's saved state says, whether or not it loaded this run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredPluginState {
    /// Whether the person has it on. The kernel never turns this off itself.
    pub enabled: bool,
    #[serde(default)]
    pub settings: Map<String, Value>,
    /// The `head_pinned` tools the person approved by name.
    #[serde(default)]
    pub approved_tools: Vec<String>,
    /// The tool names the host has already met this plugin with.
    ///
    /// A bundled plugin is approved once, the first time its tool is seen, and
    /// never again: what the person removes stays removed across a restart. A
    /// record written before this list existed carries none, so its
    /// `approved_tools` are taken as the names already met, and a tool removed
    /// before the upgrade is approved one last time.
    #[serde(default)]
    pub met_tools: Vec<String>,
    /// The `critical` hooks the plugin declared the last time it loaded.
    #[serde(default)]
    pub critical_hooks: Vec<HookEvent>,
    /// Whether it declared it keeps conversation-derived data the last time it
    /// loaded. Recorded here so a history erase still knows to clean its
    /// directory while the plugin is off, or failed to load this run.
    #[serde(default = "keeps_conversation_data")]
    pub stores_conversation_data: bool,
}

impl StoredPluginState {
    /// The state of a plugin the person has never configured: on, with nothing
    /// approved by hand.
    fn first_install() -> Self {
        Self {
            enabled: true,
            settings: Map::new(),
            approved_tools: Vec::new(),
            met_tools: Vec::new(),
            critical_hooks: Vec::new(),
            stores_conversation_data: keeps_conversation_data(),
        }
    }
}

/// The default of [`StoredPluginState::stores_conversation_data`], and of the
/// descriptor field it mirrors: a plugin that says nothing keeps conversation
/// data, so an erasure errs on forgetting.
fn keeps_conversation_data() -> bool {
    true
}

/// One plugin as the settings screen sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginView {
    pub descriptor: PluginDescriptor,
    pub enabled: bool,
    pub settings: Map<String, Value>,
    pub health: PluginHealth,
    /// Whether this run actually loaded the plugin.
    pub loaded: bool,
    pub approved_tools: Vec<String>,
    pub critical_hooks: Vec<HookEvent>,
    /// The stored revision of this plugin's state record (`0` if never saved).
    pub revision: u64,
}

/// What the kernel decides about one tool call once the hooks have spoken. The
/// strictest verdict of the chain wins, so no later hook can turn a `Deny` back
/// into an `Allow`, and the asks of the chain become one confirmation.
#[derive(Clone, Debug, PartialEq)]
pub enum BeforeToolDecision {
    Allow,
    /// Final: no later hook may turn it back into `Allow`.
    Deny(String),
    /// One card for every hook that still wants an answer.
    Ask {
        answerer: Answerer,
        reasons: Vec<LocalizedText>,
        choices: Vec<InteractionChoice>,
    },
}

/// What an `on_stimulus` chain decides about one stimulus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnStimulusOutcome {
    Continue,
    Drop,
}

/// Builds the callback surface one plugin is handed.
pub trait HostContextFactory: Send + Sync {
    fn context_for(&self, plugin_id: &PluginId) -> Arc<dyn HostContext>;
}

/// The plugins this host knows, and the state the person gave them.
pub struct PluginRegistry {
    store: CoreStore,
    secrets: SecretStore,
    loaded: RwLock<BTreeMap<PluginId, LoadedPlugin>>,
    persisted: RwLock<BTreeMap<PluginId, (StoredPluginState, u64)>>,
    /// The `static_prefix` each plugin last gave each companion.
    ///
    /// It is kept in memory only, and it is what a failing `before_turn` hook
    /// is answered with: the model's prompt then opens exactly as it did before,
    /// so the provider's prefix cache is not thrown away by one slow hook. It
    /// is forgotten by every change that would make it describe a history or a
    /// setting that is gone.
    prefixes: RwLock<BTreeMap<(PluginId, CompanionId), String>>,
    host: RwLock<Option<Arc<dyn HostContextFactory>>>,
}

impl std::fmt::Debug for PluginRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginRegistry")
            .field("loaded", &self.loaded.read().len())
            .field("persisted", &self.persisted.read().len())
            .finish_non_exhaustive()
    }
}

/// One plugin this run holds, with its declaration and health.
#[derive(Clone)]
struct LoadedPlugin {
    plugin: Arc<dyn HostPlugin>,
    descriptor: PluginDescriptor,
    health: PluginHealth,
}

/// One hook the registry will run.
#[derive(Clone)]
struct HookRun {
    plugin_id: PluginId,
    subscription: HookSubscription,
    plugin: Arc<dyn HostPlugin>,
}

/// The `SecretStore` account holding one plugin's secret settings map (JSON).
fn plugin_secret_slot(plugin_id: &PluginId) -> String {
    format!("plugin.{plugin_id}.secrets")
}

impl PluginRegistry {
    /// Loads the saved plugin state, before any plugin is registered.
    pub async fn load(store: CoreStore, secrets: SecretStore) -> KernelResult<Self> {
        let persisted = store
            .list_records::<StoredPluginState>(KIND_PLUGIN_STATE)
            .await?
            .into_iter()
            .map(|record| (PluginId::from(record.id), (record.value, record.revision)))
            .collect();
        Ok(Self {
            store,
            secrets,
            loaded: RwLock::new(BTreeMap::new()),
            persisted: RwLock::new(persisted),
            prefixes: RwLock::new(BTreeMap::new()),
            host: RwLock::new(None),
        })
    }

    /// Reads the secret settings map for one plugin.
    async fn load_plugin_secrets(&self, plugin_id: &PluginId) -> BTreeMap<String, String> {
        let slot = plugin_secret_slot(plugin_id);
        match self.secrets.get(&slot).await {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or_else(|error| {
                tracing::warn!(%error, plugin = %plugin_id, "plugin secrets could not be decoded");
                BTreeMap::new()
            }),
            Err(ene_store::StoreError::NotFound(_)) => BTreeMap::new(),
            Err(error) => {
                tracing::warn!(%error, plugin = %plugin_id, "plugin secrets could not be read");
                BTreeMap::new()
            }
        }
    }

    /// Persists (or deletes when empty) the secret settings map for one plugin.
    async fn save_plugin_secrets(
        &self,
        plugin_id: &PluginId,
        secrets: &BTreeMap<String, String>,
    ) -> KernelResult<()> {
        let slot = plugin_secret_slot(plugin_id);
        if secrets.is_empty() {
            self.secrets.delete(&slot).await?;
            return Ok(());
        }
        let encoded = serde_json::to_string(secrets)
            .map_err(|error| KernelError::internal(error.to_string()))?;
        self.secrets.set(&slot, Some(&encoded)).await?;
        Ok(())
    }

    /// Gives the registry the way to build a plugin's callback surface.
    pub fn attach_host(&self, host: Arc<dyn HostContextFactory>) {
        *self.host.write() = Some(host);
    }

    /// Registers one plugin, recording the hooks it declares as critical and
    /// the `head_pinned` tools a bundled plugin shows without asking the first
    /// time the host meets them.
    pub async fn register(
        &self,
        plugin: Arc<dyn HostPlugin>,
        bundled: bool,
    ) -> KernelResult<PluginId> {
        let descriptor = plugin.descriptor();
        let plugin_id = descriptor.id.clone();
        // The id is the name the plugin is stored, searched and filed under, and
        // the folder an erase reaches, so a malformed one is refused here rather
        // than becoming a key or a path.
        if let Err(error) = ene_domain::id::validate_plugin_id(plugin_id.as_str()) {
            return Err(KernelError::invalid("plugin_id", error.to_string()));
        }
        let (mut state, revision) = self
            .persisted
            .read()
            .get(&plugin_id)
            .cloned()
            .unwrap_or_else(|| (StoredPluginState::first_install(), 0));
        state.critical_hooks = descriptor
            .hooks
            .iter()
            .filter(|hook| hook.critical)
            .map(|hook| hook.event)
            .collect();
        state.stores_conversation_data = descriptor.stores_conversation_data;
        if bundled {
            for tool in descriptor
                .tools
                .iter()
                .filter(|tool| tool.exposure == ToolExposure::HeadPinned)
            {
                // The person approves a bundled tool once, the first time the
                // host meets its name; a name met before is left exactly as
                // they left it, so a removed approval survives the next start.
                if state.met_tools.iter().any(|name| name == &tool.name) {
                    continue;
                }
                state.met_tools.push(tool.name.clone());
                if !state.approved_tools.iter().any(|name| name == &tool.name) {
                    state.approved_tools.push(tool.name.clone());
                }
            }
        }
        let (sanitized, extracted) = split_secrets(&descriptor.settings, &state.settings);
        if !extracted.is_empty() {
            let mut stored_secrets = self.load_plugin_secrets(&plugin_id).await;
            stored_secrets.extend(extracted);
            self.save_plugin_secrets(&plugin_id, &stored_secrets)
                .await?;
            state.settings = sanitized;
        }
        let enabled = state.enabled;
        let saved_settings = state.settings.clone();
        let new_revision = self.save(&plugin_id, &state, revision).await?;
        self.persisted
            .write()
            .insert(plugin_id.clone(), (state, new_revision));
        let descriptor_settings = descriptor.settings.clone();
        self.loaded.write().insert(
            plugin_id.clone(),
            LoadedPlugin {
                plugin: plugin.clone(),
                descriptor,
                health: PluginHealth::Healthy,
            },
        );
        if enabled {
            let secrets = self.load_plugin_secrets(&plugin_id).await;
            let runtime_settings = merge_secrets(&descriptor_settings, &saved_settings, &secrets);
            self.initialize(&plugin_id, plugin, runtime_settings).await;
        }
        Ok(plugin_id)
    }

    /// Applies new settings and the on/off switch, starting or stopping the
    /// plugin to match.
    ///
    /// `expected_revision` is checked atomically by SQLite inside `put_record`,
    /// eliminating any TOCTOU window between the HTTP layer and this registry.
    pub async fn configure(
        &self,
        plugin_id: &PluginId,
        settings: Map<String, Value>,
        enabled: bool,
        approved_tools: Vec<String>,
        expected_revision: Option<u64>,
    ) -> KernelResult<u64> {
        let (revision, runtime_settings) = self
            .save_config(
                plugin_id,
                settings,
                enabled,
                approved_tools,
                expected_revision,
            )
            .await?;
        // New settings mean the prefix this plugin gave last describes settings
        // that are gone.
        self.forget_plugin_prefixes(plugin_id);
        let Some(loaded) = self.loaded.read().get(plugin_id).cloned() else {
            // The plugin is not loaded this run; its saved state still rules.
            return Ok(revision);
        };
        self.restart(plugin_id, &loaded, runtime_settings).await;
        Ok(revision)
    }

    /// Validates, separates secrets, and stores new plugin settings atomically.
    async fn save_config(
        &self,
        plugin_id: &PluginId,
        settings: Map<String, Value>,
        enabled: bool,
        approved_tools: Vec<String>,
        expected_revision: Option<u64>,
    ) -> KernelResult<(u64, Map<String, Value>)> {
        let descriptor = self
            .loaded
            .read()
            .get(plugin_id)
            .map(|loaded| loaded.descriptor.clone());
        let (mut state, current_revision) = self
            .persisted
            .read()
            .get(plugin_id)
            .cloned()
            .ok_or_else(|| KernelError::not_found(format!("plugin {plugin_id}")))?;
        // A plugin that loaded this run is validated against what it declares;
        // one that is off or failed to load keeps the settings it has, because
        // there is nothing to check them against.
        let (runtime_settings, new_secrets) = match &descriptor {
            Some(descriptor) => {
                let existing_secrets = self.load_plugin_secrets(plugin_id).await;
                let merged_saved =
                    merge_secrets(&descriptor.settings, &state.settings, &existing_secrets);
                let resolved = keep_secrets(&descriptor.settings, &merged_saved, settings);
                if !resolved.is_empty() {
                    validate_settings(&descriptor.settings, &resolved, false).map_err(|error| {
                        KernelError::invalid(error.path.clone(), error.message.clone())
                    })?;
                }
                let (sanitized, extracted) = split_secrets(&descriptor.settings, &resolved);
                state.settings = sanitized;
                (resolved, Some(extracted))
            }
            None => (state.settings.clone(), None),
        };
        state.enabled = enabled;
        state.approved_tools = approved_tools;
        let expected = expected_revision.unwrap_or(current_revision);
        let new_revision = self
            .store
            .put_record(
                KIND_PLUGIN_STATE,
                plugin_id.as_str(),
                expected,
                &state,
                &now_iso8601(),
            )
            .await?;
        if let Some(secrets) = new_secrets {
            self.save_plugin_secrets(plugin_id, &secrets).await?;
        }
        self.persisted
            .write()
            .insert(plugin_id.clone(), (state, new_revision));
        Ok((new_revision, runtime_settings))
    }

    /// Stops the old instance and starts the new settings, when it was running.
    async fn restart(
        &self,
        plugin_id: &PluginId,
        loaded: &LoadedPlugin,
        settings: Map<String, Value>,
    ) {
        let was_enabled = self
            .persisted
            .read()
            .get(plugin_id)
            .is_some_and(|(state, _)| state.enabled);
        if let Err(error) = loaded.plugin.shutdown().await {
            tracing::warn!(%error, plugin = %plugin_id, "the plugin did not stop cleanly");
        }
        if was_enabled {
            self.initialize(plugin_id, loaded.plugin.clone(), settings)
                .await;
        }
    }

    /// Records that a plugin is down, so its critical hooks fail closed.
    pub fn mark_tripped(&self, plugin_id: &PluginId, reason: impl Into<String>) {
        if let Some(loaded) = self.loaded.write().get_mut(plugin_id) {
            loaded.health = PluginHealth::Tripped {
                reason: reason.into(),
            };
        }
    }

    /// Stops every plugin that loaded this run. A plugin that fails is logged
    /// and the next one still runs, so one broken plugin cannot hold the stop.
    pub async fn shutdown_all(&self) {
        let loaded = self.loaded.read().values().cloned().collect::<Vec<_>>();
        for plugin in loaded {
            if let Err(error) = plugin.plugin.shutdown().await {
                tracing::warn!(%error, plugin = %plugin.descriptor.id, "the plugin did not stop cleanly");
            }
        }
    }

    /// Every plugin the settings screen shows, in id order.
    pub fn views(&self) -> Vec<PluginView> {
        let persisted = self.persisted.read();
        let loaded = self.loaded.read();
        persisted
            .iter()
            .map(|(plugin_id, (state, revision))| {
                let plugin = loaded.get(plugin_id);
                PluginView {
                    descriptor: plugin.map_or_else(
                        || {
                            PluginDescriptor::new(
                                plugin_id.clone(),
                                ene_domain::types::LocalizedText::Plain(String::new()),
                                "",
                                ene_domain::types::LocalizedText::Plain(String::new()),
                            )
                        },
                        |loaded| loaded.descriptor.clone(),
                    ),
                    enabled: state.enabled,
                    settings: state.settings.clone(),
                    health: plugin.map_or_else(
                        || PluginHealth::Tripped {
                            reason: "not loaded this run".to_owned(),
                        },
                        |loaded| loaded.health.clone(),
                    ),
                    loaded: plugin.is_some(),
                    approved_tools: state.approved_tools.clone(),
                    critical_hooks: state.critical_hooks.clone(),
                    revision: *revision,
                }
            })
            .collect()
    }

    /// Every slot the enabled plugins declare.
    pub fn model_slot_declarations(&self) -> Vec<ModelSlotDecl> {
        let mut slots = Vec::new();
        for plugin in self.running() {
            slots.extend(plugin.descriptor.model_slots.clone());
        }
        slots
    }

    /// The first enabled plugin (by id) offering `adapter` for `modality`.
    pub fn provider(&self, adapter: &str, modality: Modality) -> Option<Arc<dyn HostPlugin>> {
        self.running()
            .into_iter()
            .find(|plugin| {
                plugin.descriptor.providers.iter().any(|provider| {
                    provider.id == adapter && provider.modalities.contains(&modality)
                })
            })
            .map(|plugin| plugin.plugin.clone())
    }

    /// The first enabled plugin (by id) offering `adapter` for any modality.
    pub fn provider_for(&self, adapter: &str) -> Option<Arc<dyn HostPlugin>> {
        self.running()
            .into_iter()
            .find(|plugin| {
                plugin
                    .descriptor
                    .providers
                    .iter()
                    .any(|provider| provider.id == adapter)
            })
            .map(|plugin| plugin.plugin.clone())
    }

    /// The tools the head keeps pinned: internal, quick, and approved.
    pub fn head_pinned_tools(&self) -> Vec<(PluginId, ToolDef)> {
        let persisted = self.persisted.read();
        let mut tools = Vec::new();
        for (plugin_id, plugin) in self.loaded.read().iter() {
            let Some((state, _)) = persisted.get(plugin_id) else {
                continue;
            };
            if !state.enabled || plugin.health != PluginHealth::Healthy {
                continue;
            }
            for tool in &plugin.descriptor.tools {
                let internal = tool.exposure == ToolExposure::HeadPinned
                    && !tool.external_io
                    && tool.risk != Risk::External
                    && !tool.command;
                let approved = state.approved_tools.iter().any(|name| name == &tool.name);
                if internal && approved {
                    tools.push((plugin_id.clone(), tool.clone()));
                }
            }
        }
        tools
    }

    /// Runs the `on_stimulus` chain and applies only what a patch may change.
    ///
    /// A hook is skipped when it declared `kinds` that do not cover this one, so
    /// ordinary replies never wait on a watcher that has nothing to say about
    /// them. A stimulus a plugin alone can drop is withheld while an enabled
    /// `critical` `on_stimulus` hook cannot run, exactly as a failing critical
    /// hook withholds it: a privacy watcher that is down, or that failed to
    /// load, must not let what it protects through.
    pub async fn run_on_stimulus(
        &self,
        stimulus: &mut Stimulus,
        cancel: &CancellationToken,
    ) -> OnStimulusOutcome {
        self.stimulus_chain(stimulus, cancel, false).await
    }

    /// Runs the `on_stimulus` chain for the `time.idle` the host raises on a
    /// timer, and answers what the chain decided.
    ///
    /// Nothing else limits how often the companion would speak up, so a hook
    /// that fails or times out drops the stimulus here: a watcher that cannot
    /// judge an idle moment must not let the companion talk into it
    /// ([core-concepts](docs/design/core-concepts.md)).
    pub async fn run_on_stimulus_strictly(
        &self,
        stimulus: &mut Stimulus,
        cancel: &CancellationToken,
    ) -> OnStimulusOutcome {
        self.stimulus_chain(stimulus, cancel, true).await
    }

    /// Runs the `on_stimulus` chain, answering `Drop` when a hook that failed
    /// leaves the stimulus unsaid as well as when one asked for it to go.
    async fn stimulus_chain(
        &self,
        stimulus: &mut Stimulus,
        cancel: &CancellationToken,
        drop_on_failure: bool,
    ) -> OnStimulusOutcome {
        if stimulus.kind.can_drop()
            && let Some(gap) = self.fail_closed(HookEvent::OnStimulus)
        {
            tracing::warn!(
                gap,
                kind = ?stimulus.kind,
                "an enabled critical stimulus hook cannot run, so a droppable stimulus is withheld"
            );
            return OnStimulusOutcome::Drop;
        }
        for run in self.subscribers(HookEvent::OnStimulus) {
            if !run.subscription.kinds.is_empty()
                && !run.subscription.kinds.contains(&stimulus.kind)
            {
                continue;
            }
            let input = OnStimulusInput {
                stimulus: stimulus.clone(),
            };
            let answer = self
                .run_hook(&run, cancel, |extension| extension.on_stimulus(input))
                .await;
            if apply_stimulus_answer(stimulus, &run, answer, drop_on_failure)
                == OnStimulusOutcome::Drop
            {
                return OnStimulusOutcome::Drop;
            }
        }
        OnStimulusOutcome::Continue
    }

    /// Runs the `before_turn` chain and answers its two slots, sorted by id.
    ///
    /// A hook that fails or times out contributes the prefix it gave this
    /// companion last, so the prompt still opens exactly as the provider cached
    /// it: one slow hook does not throw the prefix cache away.
    pub async fn run_before_turn(
        &self,
        input: &BeforeTurnInput,
        cancel: &CancellationToken,
    ) -> (Vec<(PluginId, String)>, Vec<(PluginId, String)>) {
        let mut prefixes = Vec::new();
        let mut tails = Vec::new();
        for run in self.subscribers(HookEvent::BeforeTurn) {
            let contribution = self
                .run_hook(&run, cancel, |extension| {
                    extension.before_turn(input.clone())
                })
                .await;
            match contribution {
                Ok(PromptContribution {
                    static_prefix,
                    dynamic_tail,
                }) => {
                    self.remember_prefix(
                        &run.plugin_id,
                        &input.companion_id,
                        static_prefix.as_deref(),
                    );
                    push_text(&mut prefixes, &run.plugin_id, static_prefix);
                    push_text(&mut tails, &run.plugin_id, dynamic_tail);
                }
                Err(error) => {
                    tracing::warn!(%error, plugin = %run.plugin_id, "a before_turn hook failed");
                    let last = self.recall_prefix(&run.plugin_id, &input.companion_id);
                    push_text(&mut prefixes, &run.plugin_id, last);
                }
            }
        }
        prefixes.sort_by(|left, right| left.0.cmp(&right.0));
        tails.sort_by(|left, right| left.0.cmp(&right.0));
        (prefixes, tails)
    }

    /// Keeps the prefix one plugin gave one companion, or forgets the one it
    /// gave before when it now says nothing.
    fn remember_prefix(
        &self,
        plugin_id: &PluginId,
        companion_id: &CompanionId,
        prefix: Option<&str>,
    ) {
        let key = (plugin_id.clone(), companion_id.clone());
        match prefix.filter(|text| !text.trim().is_empty()) {
            Some(text) => {
                self.prefixes.write().insert(key, text.to_owned());
            }
            None => {
                self.prefixes.write().remove(&key);
            }
        }
    }

    /// The prefix one plugin gave one companion last, while it still describes
    /// a history that exists.
    fn recall_prefix(&self, plugin_id: &PluginId, companion_id: &CompanionId) -> Option<String> {
        self.prefixes
            .read()
            .get(&(plugin_id.clone(), companion_id.clone()))
            .cloned()
    }

    /// Forgets the kept prefixes of one companion, or of every companion when
    /// none is named: the history they describe is gone.
    pub fn forget_companion_prefixes(&self, companion_id: Option<&CompanionId>) {
        match companion_id {
            Some(companion_id) => self
                .prefixes
                .write()
                .retain(|(_, companion), _| companion != companion_id),
            None => self.prefixes.write().clear(),
        }
    }

    /// Forgets the prefixes one plugin gave, because its own data or its own
    /// settings changed under them.
    fn forget_plugin_prefixes(&self, plugin_id: &PluginId) {
        self.prefixes
            .write()
            .retain(|(plugin, _), _| plugin != plugin_id);
    }

    /// Runs the `before_tool` pipeline: fail-closed first, then the veto chain.
    ///
    /// The chain never stops at an `Ask`, because a later `Deny` must still be
    /// heard; the asks of the whole chain become one confirmation instead. When
    /// the person has answered, the asks that answer covers are settled, so only
    /// what is left is asked again.
    pub async fn run_before_tool(
        &self,
        call: &FrozenCall,
        approval: &ToolApprovalContext,
        cancel: &CancellationToken,
    ) -> BeforeToolDecision {
        if let Some(gap) = self.fail_closed(HookEvent::BeforeTool) {
            return BeforeToolDecision::Deny(format!("refused while {gap}"));
        }
        let mut asked: Vec<(PluginId, AskRequest)> = Vec::new();
        for run in self.subscribers(HookEvent::BeforeTool) {
            let input = BeforeToolInput {
                call: call.clone(),
                context: ToolApprovalContext {
                    answer: approval.answer.as_ref().map(|answer| ApprovalAnswer {
                        answerer: answer.answerer,
                        // A choice belongs to the hook that offered it, so no
                        // hook can read another plugin's permission as its own.
                        choice_id: own_choice(&run.plugin_id, answer.choice_id.as_deref()),
                    }),
                    ..approval.clone()
                },
            };
            match self
                .run_hook(&run, cancel, |extension| extension.before_tool(input))
                .await
            {
                Ok(BeforeToolVerdict::Allow) => {}
                Ok(BeforeToolVerdict::Deny { reason }) => {
                    return BeforeToolDecision::Deny(reason);
                }
                Ok(BeforeToolVerdict::Ask(request)) => {
                    if !settled(approval.answer.as_ref(), request.answerer) {
                        asked.push((run.plugin_id.clone(), request));
                    }
                }
                Err(error) => {
                    if run.subscription.critical {
                        return BeforeToolDecision::Deny(format!(
                            "refused because {} is down: {error}",
                            run.plugin_id
                        ));
                    }
                    tracing::warn!(%error, plugin = %run.plugin_id, "an advisory tool hook failed");
                }
            }
        }
        if asked.is_empty() {
            return BeforeToolDecision::Allow;
        }
        // One ask can only be answered by the person when any hook asked for
        // the person, and the ids carry the plugin that offered them.
        let answerer = if asked
            .iter()
            .any(|(_, request)| request.answerer == Answerer::User)
        {
            Answerer::User
        } else {
            Answerer::Companion
        };
        let reasons = asked
            .iter()
            .map(|(_, request)| request.reason.clone())
            .collect();
        let choices = asked
            .into_iter()
            .flat_map(|(plugin_id, request)| {
                request
                    .choices
                    .into_iter()
                    .map(move |choice| InteractionChoice {
                        id: format!("{plugin_id}/{}", choice.id),
                        ..choice
                    })
            })
            .collect();
        BeforeToolDecision::Ask {
            answerer,
            reasons,
            choices,
        }
    }

    /// Runs the `after_tool` audit hooks, best effort.
    ///
    /// The turn hands over a token of its own rather than the one that stops
    /// it, so an audit entry is still written when the person stops the turn the
    /// call belonged to.
    pub async fn run_after_tool(&self, input: &AfterToolInput, cancel: &CancellationToken) {
        for run in self.subscribers(HookEvent::AfterTool) {
            if let Err(error) = self
                .run_hook(&run, cancel, |extension| {
                    extension.after_tool(input.clone())
                })
                .await
            {
                tracing::warn!(%error, plugin = %run.plugin_id, "an after_tool hook failed");
            }
        }
    }

    /// The enabled, healthy plugins whose `on_compact` hook hears a compaction,
    /// in id order.
    pub fn on_compact_plugins(&self) -> Vec<PluginId> {
        self.subscribers(HookEvent::OnCompact)
            .into_iter()
            .map(|run| run.plugin_id)
            .collect()
    }

    /// Runs one plugin's `on_compact` hook over one chunk, and answers whether
    /// it finished it: a plugin that is off, down or failing has finished
    /// nothing, and what it was handed is offered again next time.
    pub async fn run_on_compact_for(
        &self,
        plugin_id: &PluginId,
        input: &OnCompactInput,
        cancel: &CancellationToken,
    ) -> bool {
        let Some(run) = self
            .subscribers(HookEvent::OnCompact)
            .into_iter()
            .find(|run| &run.plugin_id == plugin_id)
        else {
            return false;
        };
        match self
            .run_hook(&run, cancel, |extension| {
                extension.on_compact(input.clone())
            })
            .await
        {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    %error,
                    plugin = %plugin_id,
                    "an on_compact hook did not finish, so its range is offered again"
                );
                false
            }
        }
    }

    /// Forgets the compaction cursors that point into data which is gone.
    pub async fn forget_cursors(
        &self,
        companion_id: Option<&CompanionId>,
        plugin_id: Option<&PluginId>,
    ) {
        crate::compact::forget_cursors(&self.store, companion_id, plugin_id).await;
    }

    /// Tells every plugin that conversation data was erased and answers the
    /// plugins that did not confirm, so the erasure is not reported as complete.
    pub async fn run_on_history_erased(
        &self,
        input: &OnHistoryErasedInput,
        cancel: &CancellationToken,
    ) -> Vec<PluginId> {
        self.notify(HookEvent::OnHistoryErased, None, cancel, |extension| {
            extension.on_history_erased(input.clone())
        })
        .await
    }

    /// Tells one plugin that its own data was erased, and no other: resetting
    /// one plugin's data is not a reason to disturb the rest of the chain.
    pub async fn run_on_history_erased_for(
        &self,
        plugin_id: &PluginId,
        input: &OnHistoryErasedInput,
        cancel: &CancellationToken,
    ) -> Vec<PluginId> {
        self.notify(
            HookEvent::OnHistoryErased,
            Some(plugin_id),
            cancel,
            |extension| extension.on_history_erased(input.clone()),
        )
        .await
    }

    /// Tells every plugin one companion was deleted, and answers the failures.
    pub async fn run_on_companion_deleted(
        &self,
        companion_id: &CompanionId,
        cancel: &CancellationToken,
    ) -> Vec<PluginId> {
        let input = OnCompanionDeletedInput {
            companion_id: companion_id.clone(),
        };
        self.notify(HookEvent::OnCompanionDeleted, None, cancel, |extension| {
            extension.on_companion_deleted(input.clone())
        })
        .await
    }

    /// Whether an enabled, healthy plugin hears `event` for `kind` right now.
    ///
    /// A subscription that declares no `kinds` hears every one, exactly as the
    /// chain runs it.
    pub fn subscribes_to(&self, event: HookEvent, kind: StimulusKind) -> bool {
        self.subscribers(event)
            .into_iter()
            .any(|run| run.subscription.kinds.is_empty() || run.subscription.kinds.contains(&kind))
    }

    /// Tells the plugins that subscribe to one notification, and answers the
    /// plugins that did not confirm.
    ///
    /// `only` names the single plugin a reset of its own data concerns; every
    /// other plugin is left alone.
    async fn notify(
        &self,
        event: HookEvent,
        only: Option<&PluginId>,
        cancel: &CancellationToken,
        hook: impl Fn(&dyn Extension) -> BoxFuture<'_, anyhow::Result<()>>,
    ) -> Vec<PluginId> {
        let mut failed = Vec::new();
        for run in self
            .subscribers(event)
            .into_iter()
            .filter(|run| only.is_none_or(|only| &run.plugin_id == only))
        {
            if let Err(error) = self.run_hook(&run, cancel, &hook).await {
                tracing::warn!(
                    %error,
                    plugin = %run.plugin_id,
                    event = ?event,
                    "a notification hook failed"
                );
                failed.push(run.plugin_id);
            }
        }
        failed
    }

    /// Runs one of a plugin's own tools and answers which plugin ran it.
    ///
    /// The call travels as the plugin's own [`PluginToolCall`]: its
    /// `companion_id` lets a `head_pinned` tool act for the companion whose turn
    /// asked for it instead of guessing, and its `asked_by_person` says whether
    /// that turn answers the person's own words.
    pub async fn call_tool(
        &self,
        call: PluginToolCall,
        cancel: &CancellationToken,
    ) -> KernelResult<(PluginId, ToolCallOutput)> {
        let tool_name = call.name.clone();
        let owner = self.owner_of(&tool_name).ok_or_else(|| {
            KernelError::not_found(format!("no enabled plugin offers the tool `{tool_name}`"))
        })?;
        let extension = owner.plugin.extension().ok_or_else(|| {
            KernelError::unavailable(format!("`{tool_name}` has no extension to run in"))
        })?;
        let timeout = Duration::from_millis(u64::from(owner.timeout_ms.unwrap_or(120_000).max(1)));
        let execution = tokio::select! {
            result = tokio::time::timeout(timeout, extension.call_tool(call)) => result,
            () = cancel.cancelled() => {
                return Err(KernelError::timeout(format!("the `{tool_name}` call was stopped")));
            }
        };
        match execution {
            Ok(Ok(output)) => Ok((owner.plugin_id, output)),
            Ok(Err(error)) => Err(KernelError::unavailable(format!(
                "the `{tool_name}` tool failed: {error}"
            ))),
            Err(_) => Err(KernelError::timeout(format!(
                "the `{tool_name}` tool ran too long"
            ))),
        }
    }

    /// Whether the host knows a plugin at all, whether or not it loaded this run.
    pub fn knows(&self, plugin_id: &PluginId) -> bool {
        let known = self.persisted.read().contains_key(plugin_id);
        known || self.loaded.read().contains_key(plugin_id)
    }

    /// Whether one plugin may raise stimuli right now: it is loaded, the person
    /// left it on, it answers, and it declared `stimulus_sources`.
    pub fn declares_stimulus_sources(&self, plugin_id: &PluginId) -> bool {
        let enabled = self
            .persisted
            .read()
            .get(plugin_id)
            .is_some_and(|(state, _)| state.enabled);
        if !enabled {
            return false;
        }
        self.loaded.read().get(plugin_id).is_some_and(|loaded| {
            loaded.health == PluginHealth::Healthy && loaded.descriptor.stimulus_sources
        })
    }

    /// Every plugin whose own directory may hold conversation data, whether the
    /// person left it on and whether it loaded this run: a history erase must
    /// reach a plugin it cannot ask.
    pub fn conversation_data_stores(&self) -> Vec<PluginId> {
        self.persisted
            .read()
            .iter()
            .filter(|(_, (state, _))| state.stores_conversation_data)
            .map(|(plugin_id, _)| plugin_id.clone())
            .collect()
    }

    /// Runs one `POST /v1/plugins/{id}/action` action.
    ///
    /// Only a plugin the person left on, and that is answering, may be asked to
    /// do anything: an action is never a way to talk to a plugin that is off or
    /// whose breaker tripped.
    pub async fn invoke_action(
        &self,
        plugin_id: &PluginId,
        action: &str,
        params: Value,
    ) -> KernelResult<Value> {
        let enabled = self
            .persisted
            .read()
            .get(plugin_id)
            .map(|(state, _)| state.enabled)
            .ok_or_else(|| KernelError::not_found(format!("plugin {plugin_id}")))?;
        if !enabled {
            return Err(KernelError::conflict(format!(
                "{plugin_id} is turned off, so its actions are refused"
            )));
        }
        let loaded = self
            .loaded
            .read()
            .get(plugin_id)
            .map(|loaded| (loaded.plugin.clone(), loaded.health.clone()))
            .ok_or_else(|| {
                KernelError::unavailable(format!("{plugin_id} is not loaded this run"))
            })?;
        let (plugin, health) = loaded;
        if let PluginHealth::Tripped { reason } = health {
            return Err(KernelError::unavailable(format!(
                "{plugin_id} is down: {reason}"
            )));
        }
        let extension = plugin
            .extension()
            .ok_or_else(|| KernelError::unavailable(format!("{plugin_id} offers no actions")))?;
        // A page a person is waiting on may not hang on a plugin that never
        // answers: the wait is bounded and the timeout says so.
        match tokio::time::timeout(ACTION_TIMEOUT, extension.invoke_action(action, params)).await {
            Ok(answer) => answer.map_err(|error| action_failure(plugin_id, action, &error)),
            Err(_) => Err(KernelError::timeout(format!(
                "{plugin_id} did not answer `{action}` within {} seconds",
                ACTION_TIMEOUT.as_secs()
            ))),
        }
    }

    /// Runs one typed standard resource route against the plugin that declares
    /// its `action_sets`.
    ///
    /// The first enabled, healthy plugin (by id) declaring `set` answers, and
    /// no plugin at all is `plugin_disabled`: a page whose capability the person
    /// turned off says so instead of showing an empty list
    /// ([plugins](docs/design/plugins.md) 3-6).
    pub async fn invoke_action_set(
        &self,
        set: &str,
        action: &str,
        params: Value,
    ) -> KernelResult<Value> {
        let plugin_id = self.action_set_provider(set, action).ok_or_else(|| {
            KernelError::plugin_disabled(format!("no enabled plugin provides `{set}`"))
        })?;
        self.invoke_action(&plugin_id, action, params).await
    }

    /// The first enabled, healthy plugin declaring `set`, when it also offers
    /// `action` (or declares no action list for it).
    fn action_set_provider(&self, set: &str, action: &str) -> Option<PluginId> {
        self.running()
            .into_iter()
            .find(|loaded| {
                loaded
                    .descriptor
                    .action_sets
                    .get(set)
                    .is_some_and(|actions| {
                        actions.is_empty() || actions.iter().any(|it| it == action)
                    })
            })
            .map(|loaded| loaded.descriptor.id)
    }

    /// Erases one plugin's data and tells the plugin about it.
    ///
    /// `DELETE /v1/plugins/{id}/data` promises both halves of what a plugin
    /// kept: its conversation-derived and its setting-derived rows, plus its own
    /// directory, in the KV and in the search index ([api](docs/api.md) 5).
    pub async fn erase_data(&self, plugin_id: &PluginId) -> KernelResult<()> {
        self.store.erase_plugin_kv(plugin_id, false).await?;
        self.store.erase_plugin_index(plugin_id, true).await?;
        self.secrets.delete(&plugin_secret_slot(plugin_id)).await?;
        // What the plugin was handed of any timeline describes data it no longer
        // keeps, and the prefix it gave describes data it no longer has.
        self.forget_cursors(None, Some(plugin_id)).await;
        self.forget_plugin_prefixes(plugin_id);
        if let Some(directory) = self.store.plugin_data_dir(plugin_id) {
            match std::fs::remove_dir_all(&directory) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(KernelError::partial_erase(format!(
                        "{plugin_id} data directory: {error}"
                    )));
                }
            }
        }
        Ok(())
    }

    async fn initialize(
        &self,
        plugin_id: &PluginId,
        plugin: Arc<dyn HostPlugin>,
        settings: Map<String, Value>,
    ) {
        let host = self.host.read().clone();
        let Some(host) = host else {
            return;
        };
        match plugin
            .initialize(host.context_for(plugin_id), settings)
            .await
        {
            Ok(()) => {
                // A plugin that starts is no longer down, so its critical hooks
                // block nothing again.
                if let Some(loaded) = self.loaded.write().get_mut(plugin_id) {
                    loaded.health = PluginHealth::Healthy;
                }
            }
            Err(error) => {
                tracing::warn!(%error, plugin = %plugin_id, "the plugin did not start");
                self.mark_tripped(plugin_id, error.to_string());
            }
        }
    }

    async fn save(
        &self,
        plugin_id: &PluginId,
        state: &StoredPluginState,
        expected_revision: u64,
    ) -> KernelResult<u64> {
        let revision = self
            .store
            .put_record(
                KIND_PLUGIN_STATE,
                plugin_id.as_str(),
                expected_revision,
                state,
                &now_iso8601(),
            )
            .await?;
        Ok(revision)
    }

    /// Every enabled, healthy plugin, in id order.
    fn running(&self) -> Vec<LoadedPlugin> {
        let persisted = self.persisted.read();
        self.loaded
            .read()
            .iter()
            .filter(|(plugin_id, plugin)| {
                plugin.health == PluginHealth::Healthy
                    && persisted
                        .get(*plugin_id)
                        .is_some_and(|(state, _)| state.enabled)
            })
            .map(|(_, plugin)| plugin.clone())
            .collect()
    }

    fn owner_of(&self, tool_name: &str) -> Option<OwnedTool> {
        let persisted = self.persisted.read();
        for (plugin_id, plugin) in self.loaded.read().iter() {
            if !persisted
                .get(plugin_id)
                .is_some_and(|(state, _)| state.enabled)
            {
                continue;
            }
            if plugin.health != PluginHealth::Healthy {
                continue;
            }
            if let Some(tool) = plugin
                .descriptor
                .tools
                .iter()
                .find(|tool| tool.name == tool_name)
            {
                return Some(OwnedTool {
                    plugin_id: plugin_id.clone(),
                    plugin: plugin.plugin.clone(),
                    timeout_ms: tool.timeout_ms,
                });
            }
        }
        None
    }

    fn subscribers(&self, event: HookEvent) -> Vec<HookRun> {
        let persisted = self.persisted.read();
        let mut runs: Vec<HookRun> = self
            .loaded
            .read()
            .iter()
            .filter(|(plugin_id, plugin)| {
                plugin.health == PluginHealth::Healthy
                    && persisted
                        .get(*plugin_id)
                        .is_some_and(|(state, _)| state.enabled)
            })
            .filter_map(|(plugin_id, plugin)| {
                let subscription = plugin
                    .descriptor
                    .hooks
                    .iter()
                    .find(|hook| hook.event == event)?
                    .clone();
                Some(HookRun {
                    plugin_id: plugin_id.clone(),
                    subscription,
                    plugin: plugin.plugin.clone(),
                })
            })
            .collect();
        runs.sort_by(|left, right| {
            left.subscription
                .priority
                .cmp(&right.subscription.priority)
                .then_with(|| left.plugin_id.cmp(&right.plugin_id))
        });
        runs
    }

    /// Why an enabled critical hook of `event` cannot run, if it cannot.
    fn fail_closed(&self, event: HookEvent) -> Option<String> {
        let persisted = self.persisted.read();
        let loaded = self.loaded.read();
        for (plugin_id, (state, _)) in persisted.iter() {
            if !state.enabled || !state.critical_hooks.contains(&event) {
                continue;
            }
            let Some(plugin) = loaded.get(plugin_id) else {
                return Some(format!("{plugin_id} is not loaded this run"));
            };
            if let PluginHealth::Tripped { reason } = &plugin.health {
                return Some(format!("{plugin_id} is down: {reason}"));
            }
        }
        None
    }

    /// Runs one hook of one plugin with its own timeout, and stops it with the
    /// turn. A plugin with no extension has nothing to answer with, which its
    /// `critical` subscription turns into a refusal.
    async fn run_hook<T>(
        &self,
        run: &HookRun,
        cancel: &CancellationToken,
        hook: impl FnOnce(&dyn Extension) -> BoxFuture<'_, anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let Some(extension) = run.plugin.extension() else {
            return Err(anyhow::anyhow!("{} offers no extension", run.plugin_id));
        };
        let timeout = Duration::from_millis(u64::from(run.subscription.timeout_ms.max(1)));
        let outcome = tokio::select! {
            result = tokio::time::timeout(timeout, hook(extension)) => result,
            () = cancel.cancelled() => {
                return Err(anyhow::anyhow!("the turn was stopped before the hook answered"));
            }
        };
        outcome.unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "the `{}` hook did not answer in {} ms",
                run.plugin_id,
                run.subscription.timeout_ms
            ))
        })
    }
}

/// Whether the answer settles an ask meant for `answerer`: the person settles
/// every ask, the companion only its own.
fn settled(answer: Option<&ApprovalAnswer>, answerer: Answerer) -> bool {
    answer
        .is_some_and(|answer| answer.answerer == Answerer::User || answerer == Answerer::Companion)
}

/// One refused action as the wire boundary reads it.
///
/// A plugin that answered with a typed [`ActionError`] keeps its meaning, so
/// `/v1/memories/{id}` still answers `404 not_found` or `409 changed_elsewhere`
/// rather than one flat `unavailable`. Anything else stays a plugin that failed.
///
/// The typed error is looked for down the whole chain, because a plugin that
/// adds `.context(...)` to what it returns must not lose the reason its caller
/// reads.
fn action_failure(plugin_id: &PluginId, action: &str, error: &anyhow::Error) -> KernelError {
    match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ActionError>())
    {
        Some(ActionError::NotFound(message)) => KernelError::not_found(message.clone()),
        Some(ActionError::ChangedElsewhere(message)) => {
            KernelError::changed_elsewhere(message.clone())
        }
        Some(ActionError::InvalidInput { field, message }) => KernelError::invalid(
            field.clone().unwrap_or_else(|| "params".to_owned()),
            message,
        ),
        None => KernelError::unavailable(format!("{plugin_id} refused `{action}`: {error}")),
    }
}

/// The choice one hook offered, as that hook sees it again: the merged ids carry
/// the plugin that offered them, and another plugin's choice is not its own.
fn own_choice(plugin_id: &PluginId, choice_id: Option<&str>) -> Option<String> {
    choice_id?
        .strip_prefix(plugin_id.as_str())?
        .strip_prefix('/')
        .map(str::to_owned)
}

/// One tool with the plugin that owns it.
struct OwnedTool {
    plugin_id: PluginId,
    plugin: Arc<dyn HostPlugin>,
    timeout_ms: Option<u32>,
}

fn push_text(slot: &mut Vec<(PluginId, String)>, plugin_id: &PluginId, text: Option<String>) {
    if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
        slot.push((plugin_id.clone(), text));
    }
}

/// Applies one `on_stimulus` answer and answers what it did to the stimulus.
///
/// The kinds the host alone may raise (`user.text`, `schedule.due`, `work.*`,
/// `interaction.opened`, `companion.relay`, `presence.returned`) can be masked
/// or annotated but never dropped: what the person said, or what a plugin was
/// asked to deliver, may not disappear because a hook broke or misbehaved.
fn apply_stimulus_answer(
    stimulus: &mut Stimulus,
    run: &HookRun,
    answer: anyhow::Result<OnStimulusOutput>,
    drop_on_failure: bool,
) -> OnStimulusOutcome {
    match answer {
        Ok(OnStimulusOutput::Mutate { patch }) => {
            stimulus.apply_patch(patch);
            OnStimulusOutcome::Continue
        }
        Ok(OnStimulusOutput::Drop) => dropped(stimulus, run),
        Ok(OnStimulusOutput::Continue) => OnStimulusOutcome::Continue,
        Err(error) => failed_hook(stimulus, run, &error, drop_on_failure),
    }
}

/// What one `Drop` answer does: only a kind that may be dropped goes.
fn dropped(stimulus: &Stimulus, run: &HookRun) -> OnStimulusOutcome {
    if stimulus.kind.can_drop() {
        return OnStimulusOutcome::Drop;
    }
    tracing::warn!(
        plugin = %run.plugin_id,
        kind = ?stimulus.kind,
        "the hook asked to drop a stimulus that may never be dropped; it continues"
    );
    OnStimulusOutcome::Continue
}

/// What a failing hook does: a critical one still drops a kind that may be
/// dropped, so a privacy watcher that is down cannot leak what it protects. The
/// `time.idle` the host raises on a timer goes for the same reason whichever
/// hook failed.
fn failed_hook(
    stimulus: &Stimulus,
    run: &HookRun,
    error: &anyhow::Error,
    drop_on_failure: bool,
) -> OnStimulusOutcome {
    if (run.subscription.critical || drop_on_failure) && stimulus.kind.can_drop() {
        tracing::warn!(
            %error,
            plugin = %run.plugin_id,
            kind = ?stimulus.kind,
            "a stimulus hook failed, so a stimulus that may be withheld is"
        );
        return OnStimulusOutcome::Drop;
    }
    tracing::warn!(
        %error,
        plugin = %run.plugin_id,
        kind = ?stimulus.kind,
        critical = run.subscription.critical,
        "a stimulus hook failed; the stimulus continues"
    );
    OnStimulusOutcome::Continue
}

/// The way a plugin context reaches the running kernel, and the reason the
/// kernel can hold contexts without holding them alive: the kernel is kept
/// weakly, so a plugin that keeps its context keeps no cycle.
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
/// context.
///
/// A hook that started before an erasure reads the count it saw then, and reads
/// it again right before it writes: a value that moved means the history the
/// write describes is gone, so the write is discarded instead of resurrecting
/// it.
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

/// The callback surface one plugin gets: its own KV area, its own half of the
/// hybrid search index, its companion's history, the host's blobs and the model
/// router.
pub struct KernelHostContext {
    store: CoreStore,
    router: Arc<ModelRouter>,
    /// The host's blobs, when it keeps any.
    blobs: Option<Arc<dyn BlobReader>>,
    plugin_id: PluginId,
    data_dir: Option<PathBuf>,
    /// The kernel this plugin talks to, filled in once the kernel exists: a
    /// plugin may raise a stimulus, but it does not keep the kernel alive, and
    /// the kernel keeps no context of its own.
    stimuli: StimulusHandle,
    /// The kernel's count of conversation erasures, which a background hook
    /// reads to discard a write the erasure has made stale.
    erasures: EraseGeneration,
}

impl std::fmt::Debug for KernelHostContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KernelHostContext")
            .field("plugin_id", &self.plugin_id)
            .field("data_dir", &self.data_dir)
            .field("stimuli", &self.stimuli.is_attached())
            .field("erase_generation", &self.erasures.get())
            .finish_non_exhaustive()
    }
}

impl KernelHostContext {
    /// The context of one plugin.
    pub fn new(
        store: CoreStore,
        router: Arc<ModelRouter>,
        blobs: Option<Arc<dyn BlobReader>>,
        plugin_id: PluginId,
        stimuli: StimulusHandle,
        erasures: EraseGeneration,
    ) -> Self {
        let data_dir = store.plugin_data_dir(&plugin_id);
        Self {
            store,
            router,
            blobs,
            plugin_id,
            data_dir,
            stimuli,
            erasures,
        }
    }
}

/// What a plugin may not do through this kernel yet.
fn unsupported(method: &str) -> anyhow::Error {
    anyhow::anyhow!("the kernel does not offer `{method}` to plugins yet")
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
            let entry = self.store.kv_get(&self.plugin_id, &key).await?;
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
            self.store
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
            self.store.kv_delete(&self.plugin_id, &key).await?;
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
            self.router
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
            self.router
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

    fn history_search(
        &self,
        companion_id: &CompanionId,
        query: &str,
        limit: Option<u32>,
    ) -> BoxFuture<'_, anyhow::Result<Vec<HistorySearchHit>>> {
        let companion_id = companion_id.clone();
        let query = query.to_owned();
        Box::pin(async move {
            let hits = self
                .store
                .search_companion_history(&companion_id, &query, limit.unwrap_or(20))
                .await?;
            Ok(hits
                .into_iter()
                .map(|hit| HistorySearchHit {
                    message_id: hit.id,
                    speaker_name: hit.speaker_name,
                    text: hit.text,
                    created_at: hit.created_at,
                })
                .collect())
        })
    }

    /// A plugin may only raise the kinds of stimulus the host leaves to plugins:
    /// a schedule coming due, or an event of its own. What the person said, and
    /// what the host itself observed, cannot be forged through this call.
    ///
    /// It also has to have declared itself a stimulus source, and the person has
    /// to have left it on, before a single stimulus enters the attention layer.
    fn emit_stimulus(&self, stimulus: Stimulus) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            if !stimulus.kind.plugin_emittable() {
                return Err(anyhow::anyhow!(
                    "a plugin may not emit {:?}: only the host raises that kind",
                    stimulus.kind
                ));
            }
            let kernel = self.stimuli.kernel().ok_or_else(|| {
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
        Box::pin(async move { Ok(crate::settings::load(&self.store).await?.timezone) })
    }

    /// How many times conversation data has been erased, so a hook that started
    /// before an erase can tell its work is about a history that is gone.
    fn erase_generation(&self) -> u64 {
        self.erasures.get()
    }

    /// One blob's bytes, read through the host's own blob store. A host that
    /// keeps none says so instead of handing back an empty image.
    fn read_blob<'a>(&'a self, blob_id: &'a BlobId) -> BoxFuture<'a, anyhow::Result<BlobData>> {
        let blobs = self.blobs.clone();
        Box::pin(async move {
            let Some(blobs) = blobs else {
                return Err(unsupported("host/blob.read"));
            };
            blobs.read_blob(blob_id).await
        })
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
            self.store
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
            let doc = self.store.get_plugin_index(&self.plugin_id, id).await?;
            doc.map(index_document).transpose()
        })
    }

    fn index_delete<'a>(&'a self, id: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.store.delete_plugin_index(&self.plugin_id, id).await?;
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
