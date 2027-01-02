//! The plugin registry: loading, configuring and running the plugins the host
//! knows, over the state [`state`] holds and the hook chain [`hooks`] runs.
//!
//! [`state`]: super::state
//! [`hooks`]: super::hooks

use super::{
    context::{KernelEnvironment, KernelHostContext},
    state::{
        KIND_PLUGIN_RUNTIME_META, LoadedPlugin, PluginHealth, PluginRuntimeMeta, PluginSlot,
        PluginView, StoredPluginState, plugin_secret_slot,
    },
};
use crate::{
    error::{KernelError, KernelResult},
    resident::clock::now_iso8601,
};
use ene_domain::{
    id::{CompanionId, PluginId},
    settings::{keep_secrets, merge_secrets, split_secrets, validate_settings},
    types::{LocalizedText, Modality, Risk, ToolDef, ToolExposure},
};
use ene_plugin_abi::{
    actions::ActionError,
    descriptor::{ModelSlotDecl, PluginDescriptor},
    hooks::ToolCallOutput,
    host::{ActionRpcError, Extension, HostContextServerHandle, PluginHandle, PluginToolCall},
};
use ene_store::{CoreStore, SettingsStore, credentials::SecretStore, settings::PluginSettingsData};
use parking_lot::RwLock;
use serde_json::{Map, Value};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

/// How long one `POST /v1/plugins/{id}/action` action may take: a person is
/// waiting on the screen that asked for it.
const ACTION_TIMEOUT: Duration = Duration::from_secs(30);

/// The plugins this host knows, and the state the person gave them.
pub struct PluginRegistry {
    store: CoreStore,
    settings: SettingsStore,
    secrets: SecretStore,
    /// Serializes the runtime lifecycle transitions — `register`, `configure`
    /// and `shutdown_all` — so two of them never interleave their
    /// `keep_context`/`drop_context`/start/stop steps and never leave the saved
    /// switch disagreeing with the session that is actually running.
    lifecycle: tokio::sync::Mutex<()>,
    /// The instance each plugin loaded this run, shared with the disconnect
    /// watcher of each one so a plugin that stops answering is marked `Tripped`
    /// without waiting for the next call to it.
    loaded: Arc<RwLock<BTreeMap<PluginId, LoadedPlugin>>>,
    /// The serving task behind each running plugin's `HostContext`, revoked
    /// before the plugin is stopped and when the registry goes away: a call it
    /// starts afterwards fails at once, while one already inside a `#[no_cancel]`
    /// method still finishes.
    active_contexts: RwLock<BTreeMap<PluginId, HostContextServerHandle>>,
    /// The watcher of each loaded plugin, waiting on `PluginHandle::closed`,
    /// aborted before the registry stops the plugin so a clean shutdown is
    /// never mistaken for a crash.
    watchers: RwLock<BTreeMap<PluginId, tokio::task::JoinHandle<()>>>,
    /// Merged view of `SettingsStore` (human-facing settings) and
    /// `plugin_runtime_meta` (SQLite internal metadata), kept in memory so
    /// critical hooks still fail closed while a plugin is off or failed to load.
    persisted: RwLock<BTreeMap<PluginId, Arc<(StoredPluginState, u64)>>>,
    /// SQLite `plugin_runtime_meta` records with their own SQLite revisions.
    runtime_meta: RwLock<BTreeMap<PluginId, (PluginRuntimeMeta, u64)>>,
    /// Reasons plugins failed to load this run (e.g. ABI mismatch, startup
    /// crash, or descriptor id mismatch), surfaced in [`Self::views`] and
    /// fail-closed diagnostics.
    pub(super) load_failures: RwLock<BTreeMap<PluginId, String>>,
    /// The `static_prefix` each plugin last gave each companion, in memory only
    /// and what a failing `before_turn` hook is answered with, so one slow hook
    /// does not throw the provider's prefix cache away.
    pub(super) prefixes: RwLock<BTreeMap<(PluginId, CompanionId), String>>,
    /// What one plugin context is built from, filled in once the kernel exists.
    environment: RwLock<Option<KernelEnvironment>>,
}

impl std::fmt::Debug for PluginRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginRegistry")
            .field("loaded", &self.loaded.read().len())
            .field("active_contexts", &self.active_contexts.read().len())
            .field("persisted", &self.persisted.read().len())
            .finish_non_exhaustive()
    }
}

impl PluginRegistry {
    /// Loads saved plugin settings and internal runtime metadata before any
    /// plugin is registered.
    pub async fn load(
        store: CoreStore,
        settings: SettingsStore,
        secrets: SecretStore,
    ) -> KernelResult<Self> {
        let saved_settings = settings.list_plugins();
        let saved_meta: BTreeMap<PluginId, (PluginRuntimeMeta, u64)> = store
            .list_records::<PluginRuntimeMeta>(KIND_PLUGIN_RUNTIME_META)
            .await?
            .into_iter()
            .map(|record| (PluginId::from(record.id), (record.value, record.revision)))
            .collect();
        let mut ids: std::collections::BTreeSet<PluginId> =
            saved_settings.keys().cloned().collect();
        ids.extend(saved_meta.keys().cloned());

        let mut persisted = BTreeMap::new();
        for id in ids {
            let (pset, settings_rev) = saved_settings
                .get(&id)
                .cloned()
                .unwrap_or_else(|| (PluginSettingsData::default(), 0));
            let meta = saved_meta
                .get(&id)
                .map_or_else(PluginRuntimeMeta::default, |(meta, _)| meta.clone());
            let approved_tools = pset
                .approved_tools
                .unwrap_or_else(|| meta.bundled_approved_tools.clone());
            let state = StoredPluginState {
                enabled: pset.enabled,
                settings: pset.settings,
                approved_tools,
                met_tools: meta.met_tools,
                critical_hooks: meta.critical_hooks,
                stores_conversation_data: meta.stores_conversation_data,
            };
            persisted.insert(id, Arc::new((state, settings_rev)));
        }
        Ok(Self {
            store,
            settings,
            secrets,
            lifecycle: tokio::sync::Mutex::new(()),
            loaded: Arc::new(RwLock::new(BTreeMap::new())),
            active_contexts: RwLock::new(BTreeMap::new()),
            watchers: RwLock::new(BTreeMap::new()),
            persisted: RwLock::new(persisted),
            runtime_meta: RwLock::new(saved_meta),
            load_failures: RwLock::new(BTreeMap::new()),
            prefixes: RwLock::new(BTreeMap::new()),
            environment: RwLock::new(None),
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

    /// Gives the registry what a plugin's callback surface is built from.
    pub fn attach_host(&self, environment: KernelEnvironment) {
        *self.environment.write() = Some(environment);
    }

    /// Registers one plugin, recording the hooks it declares as critical and
    /// the `head_pinned` tools a bundled plugin shows without asking the first
    /// time the host meets them.
    pub async fn register(
        &self,
        plugin: Arc<PluginHandle>,
        bundled: bool,
    ) -> KernelResult<PluginId> {
        // One lifecycle transition at a time: a re-register never interleaves
        // with a `configure` of the same plugin.
        let _transition = self.lifecycle.lock().await;
        let descriptor = plugin.descriptor().clone();
        let plugin_id = descriptor.id.clone();
        // The id is the name the plugin is stored, searched and filed under, and
        // the folder an erase reaches, so a malformed one is refused here rather
        // than becoming a key or a path.
        if let Err(error) = ene_domain::id::validate_plugin_id(plugin_id.as_str()) {
            return Err(KernelError::invalid("plugin_id", error.to_string()));
        }
        let (mut state, mut settings_rev) = self.persisted.read().get(&plugin_id).map_or_else(
            || (StoredPluginState::first_install(), 0),
            |saved| (**saved).clone(),
        );
        let (mut meta, meta_rev) = self
            .runtime_meta
            .read()
            .get(&plugin_id)
            .map_or_else(|| (PluginRuntimeMeta::default(), 0), Clone::clone);
        let prev_meta = meta.clone();
        let has_explicit_approved = self
            .settings
            .get_plugin(&plugin_id)
            .is_some_and(|(data, _)| data.approved_tools.is_some());

        meta.critical_hooks = descriptor
            .hooks
            .iter()
            .filter(|hook| hook.critical)
            .map(|hook| hook.event)
            .collect();
        meta.stores_conversation_data = descriptor.stores_conversation_data;
        state.critical_hooks = meta.critical_hooks.clone();
        state.stores_conversation_data = meta.stores_conversation_data;

        let mut approved_tools_changed = false;
        if bundled {
            for tool in descriptor
                .tools
                .iter()
                .filter(|tool| tool.exposure == ToolExposure::HeadPinned)
            {
                // The person approves a bundled tool once, the first time the
                // host meets its name; a name met before is left exactly as
                // they left it, so a removed approval survives the next start.
                if meta.met_tools.iter().any(|name| name == &tool.name) {
                    continue;
                }
                meta.met_tools.push(tool.name.clone());
                state.met_tools.push(tool.name.clone());
                if !meta
                    .bundled_approved_tools
                    .iter()
                    .any(|name| name == &tool.name)
                {
                    meta.bundled_approved_tools.push(tool.name.clone());
                }
                if !state.approved_tools.iter().any(|name| name == &tool.name) {
                    state.approved_tools.push(tool.name.clone());
                    approved_tools_changed = true;
                }
            }
        }
        let mut secrets_extracted = false;
        let (sanitized, extracted) = split_secrets(&descriptor.settings, &state.settings);
        if !extracted.is_empty() {
            let mut stored_secrets = self.load_plugin_secrets(&plugin_id).await;
            stored_secrets.extend(extracted);
            self.save_plugin_secrets(&plugin_id, &stored_secrets)
                .await?;
            state.settings = sanitized;
            secrets_extracted = true;
        }
        if meta_rev == 0 || meta != prev_meta {
            let new_meta_rev = self.save_meta(&plugin_id, &meta, meta_rev).await?;
            self.runtime_meta
                .write()
                .insert(plugin_id.clone(), (meta, new_meta_rev));
        }
        if secrets_extracted || (has_explicit_approved && approved_tools_changed) {
            let explicit_approved = has_explicit_approved.then(|| state.approved_tools.clone());
            settings_rev = self
                .save_settings(&plugin_id, &state, explicit_approved, settings_rev)
                .await?;
        }
        let enabled = state.enabled;
        let saved_settings = state.settings.clone();
        self.persisted
            .write()
            .insert(plugin_id.clone(), Arc::new((state, settings_rev)));
        let descriptor_settings = descriptor.settings.clone();
        self.load_failures.write().remove(&plugin_id);
        // A plugin registered again replaces the instance this run held, so
        // nothing of the old one keeps serving or watching.
        self.stop_watching(&plugin_id);
        self.loaded.write().insert(
            plugin_id.clone(),
            LoadedPlugin {
                plugin: plugin.clone(),
                descriptor,
                health: PluginHealth::Healthy,
            },
        );
        self.watch_disconnect(&plugin);
        if enabled {
            let secrets = self.load_plugin_secrets(&plugin_id).await;
            let runtime_settings = merge_secrets(&descriptor_settings, &saved_settings, &secrets);
            self.initialize(&plugin_id, plugin, runtime_settings).await;
        }
        Ok(plugin_id)
    }

    /// Applies new settings and the on/off switch, starting or stopping the
    /// plugin to match. `expected_revision` is checked atomically inside
    /// `put_record`, so no window is left between the HTTP layer and here.
    pub async fn configure(
        &self,
        plugin_id: &PluginId,
        settings: Map<String, Value>,
        enabled: bool,
        approved_tools: Vec<String>,
        expected_revision: Option<u64>,
    ) -> KernelResult<u64> {
        // The whole transition — the saved state and the running session — is
        // one step, so a concurrent `configure` cannot save a switch the
        // running session then contradicts.
        let _transition = self.lifecycle.lock().await;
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
        // Stop the old instance and start the new settings when it was running.
        if let Err(error) = loaded.plugin.shutdown().await {
            tracing::warn!(%error, plugin = %plugin_id, "the plugin did not stop cleanly");
        }
        // The context the old instance held describes settings that are gone.
        self.drop_context(plugin_id);
        if enabled {
            self.initialize(plugin_id, loaded.plugin.clone(), runtime_settings)
                .await;
        }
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
            .map(|saved| (**saved).clone())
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
            .save_settings(
                plugin_id,
                &state,
                Some(state.approved_tools.clone()),
                expected,
            )
            .await?;
        if let Some(secrets) = new_secrets {
            self.save_plugin_secrets(plugin_id, &secrets).await?;
        }
        self.persisted
            .write()
            .insert(plugin_id.clone(), Arc::new((state, new_revision)));
        Ok((new_revision, runtime_settings))
    }

    /// Records that a plugin could not be loaded this run (for example an ABI
    /// mismatch or startup error) so settings screens show the exact reason
    /// instead of silently dropping it.
    pub fn record_load_failure(&self, plugin_id: PluginId, reason: impl Into<String>) {
        self.load_failures.write().insert(plugin_id, reason.into());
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
    ///
    /// The disconnect watchers go first: the plugin is about to stop on
    /// purpose, which is no crash to report.
    pub async fn shutdown_all(&self) {
        let _transition = self.lifecycle.lock().await;
        for (_, watcher) in std::mem::take(&mut *self.watchers.write()) {
            watcher.abort();
        }
        let loaded = self.loaded.read().values().cloned().collect::<Vec<_>>();
        for plugin in loaded {
            if let Err(error) = plugin.plugin.shutdown().await {
                tracing::warn!(%error, plugin = %plugin.descriptor.id, "the plugin did not stop cleanly");
            }
        }
        self.active_contexts.write().clear();
    }

    /// Every plugin the host knows, with the instance this run loaded.
    pub(super) fn slots(&self) -> Vec<PluginSlot> {
        let loaded = self.loaded.read();
        self.persisted
            .read()
            .iter()
            .map(|(id, saved)| PluginSlot {
                id: id.clone(),
                saved: Arc::clone(saved),
                loaded: loaded.get(id).cloned(),
            })
            .collect()
    }

    /// Every plugin the settings screen shows, in id order.
    pub fn views(&self) -> Vec<PluginView> {
        let failures = self.load_failures.read().clone();
        let mut by_id: BTreeMap<PluginId, PluginView> = self
            .slots()
            .into_iter()
            .map(|slot| {
                let id = slot.id.clone();
                let view = PluginView {
                    descriptor: slot.loaded.as_ref().map_or_else(
                        || {
                            PluginDescriptor::new(
                                slot.id.clone(),
                                LocalizedText::Plain(String::new()),
                                "",
                                LocalizedText::Plain(String::new()),
                            )
                        },
                        |plugin| plugin.descriptor.clone(),
                    ),
                    enabled: slot.saved.0.enabled,
                    settings: slot.saved.0.settings.clone(),
                    health: slot.loaded.as_ref().map_or_else(
                        || PluginHealth::Tripped {
                            reason: failures
                                .get(&slot.id)
                                .cloned()
                                .unwrap_or_else(|| "not loaded this run".to_owned()),
                        },
                        |plugin| plugin.health.clone(),
                    ),
                    loaded: slot.loaded.is_some(),
                    approved_tools: slot.saved.0.approved_tools.clone(),
                    critical_hooks: slot.saved.0.critical_hooks.clone(),
                    revision: slot.saved.1,
                };
                (id, view)
            })
            .collect();
        for (id, reason) in failures {
            by_id.entry(id.clone()).or_insert_with(|| PluginView {
                descriptor: PluginDescriptor::new(
                    id,
                    LocalizedText::Plain(String::new()),
                    "",
                    LocalizedText::Plain(String::new()),
                ),
                enabled: false,
                settings: Map::new(),
                health: PluginHealth::Tripped { reason },
                loaded: false,
                approved_tools: Vec::new(),
                critical_hooks: Vec::new(),
                revision: 0,
            });
        }
        by_id.into_values().collect()
    }

    /// Every slot the enabled plugins declare.
    pub fn model_slot_declarations(&self) -> Vec<ModelSlotDecl> {
        self.slots()
            .iter()
            .filter_map(PluginSlot::running)
            .flat_map(|plugin| plugin.descriptor.model_slots.clone())
            .collect()
    }

    /// The first running plugin (by id) offering `adapter`, for `modality` when
    /// one is named.
    pub fn provider(&self, adapter: &str, modality: Option<Modality>) -> Option<Arc<PluginHandle>> {
        self.slots().iter().find_map(|slot| {
            let plugin = slot.running()?;
            let offers = plugin.descriptor.providers.iter().any(|provider| {
                provider.id == adapter
                    && modality.is_none_or(|it| provider.modalities.contains(&it))
            });
            offers.then(|| plugin.plugin.clone())
        })
    }

    /// The tools the head keeps pinned: internal, quick, and approved.
    pub fn head_pinned_tools(&self) -> Vec<(PluginId, ToolDef)> {
        let mut tools = Vec::new();
        for slot in self.slots().iter() {
            let Some(plugin) = slot.running() else {
                continue;
            };
            for tool in &plugin.descriptor.tools {
                let internal = tool.exposure == ToolExposure::HeadPinned
                    && !tool.external_io
                    && tool.risk != Risk::External
                    && !tool.command;
                let approved = slot
                    .saved
                    .0
                    .approved_tools
                    .iter()
                    .any(|name| name == &tool.name);
                if internal && approved {
                    tools.push((slot.id.clone(), tool.clone()));
                }
            }
        }
        tools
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
        let (plugin_id, plugin, timeout_ms) = self
            .slots()
            .iter()
            .find_map(|slot| {
                let loaded = slot.running()?;
                let tool = loaded
                    .descriptor
                    .tools
                    .iter()
                    .find(|tool| tool.name == tool_name)?;
                Some((slot.id.clone(), loaded.plugin.clone(), tool.timeout_ms))
            })
            .ok_or_else(|| {
                KernelError::not_found(format!("no enabled plugin offers the tool `{tool_name}`"))
            })?;
        let extension = plugin.extension().ok_or_else(|| {
            KernelError::unavailable(format!("`{tool_name}` has no extension to run in"))
        })?;
        let timeout = Duration::from_millis(u64::from(timeout_ms.unwrap_or(120_000).max(1)));
        let execution = tokio::select! {
            result = tokio::time::timeout(timeout, extension.call_tool(call)) => result,
            () = cancel.cancelled() => {
                return Err(KernelError::timeout(format!("the `{tool_name}` call was stopped")));
            }
        };
        match execution {
            Ok(Ok(output)) => Ok((plugin_id, output)),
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
        self.persisted.read().contains_key(plugin_id) || self.loaded.read().contains_key(plugin_id)
    }

    /// Whether one plugin may raise stimuli right now: it is loaded, the person
    /// left it on, it answers, and it declared `stimulus_sources`.
    pub fn declares_stimulus_sources(&self, plugin_id: &PluginId) -> bool {
        self.slots().iter().any(|slot| {
            &slot.id == plugin_id
                && slot
                    .running()
                    .is_some_and(|it| it.descriptor.stimulus_sources)
        })
    }

    /// Every plugin whose own directory may hold conversation data, whether the
    /// person left it on and whether it loaded this run: a history erase must
    /// reach a plugin it cannot ask.
    pub fn conversation_data_stores(&self) -> Vec<PluginId> {
        self.persisted
            .read()
            .iter()
            .filter(|(_, saved)| saved.0.stores_conversation_data)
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
            .map(|saved| saved.0.enabled)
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
        let invoked = extension.invoke_action(action.to_owned(), params);
        match tokio::time::timeout(ACTION_TIMEOUT, invoked).await {
            Ok(answer) => answer.map_err(|error| {
                action_failure(plugin_id, action, &ActionRpcError::into_anyhow(error))
            }),
            Err(_) => Err(KernelError::timeout(format!(
                "{plugin_id} did not answer `{action}` within {} seconds",
                ACTION_TIMEOUT.as_secs()
            ))),
        }
    }

    /// Runs one typed standard resource route against the plugin that declares
    /// its `action_sets`. The first enabled, healthy one by id answers, and none
    /// at all is `plugin_disabled`, never an empty list
    /// ([plugins](docs/design/plugins.md) 3-6).
    pub async fn invoke_action_set(
        &self,
        set: &str,
        action: &str,
        params: Value,
    ) -> KernelResult<Value> {
        let plugin_id = self
            .slots()
            .iter()
            .find_map(|slot| {
                let plugin = slot.running()?;
                let actions = plugin.descriptor.action_sets.get(set)?;
                (actions.is_empty() || actions.iter().any(|it| it == action))
                    .then(|| slot.id.clone())
            })
            .ok_or_else(|| {
                KernelError::plugin_disabled(format!("no enabled plugin provides `{set}`"))
            })?;
        self.invoke_action(&plugin_id, action, params).await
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
        crate::dialogue::compact::forget_cursors(&self.store, None, Some(plugin_id)).await;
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

    /// Hands a plugin its host callback surface, and keeps the serving task
    /// behind it for exactly as long as the plugin runs.
    async fn initialize(
        &self,
        plugin_id: &PluginId,
        plugin: Arc<PluginHandle>,
        settings: Map<String, Value>,
    ) {
        let environment = self.environment.read().clone();
        let Some(environment) = environment else {
            return;
        };
        let (context, server) =
            KernelHostContext::new(environment, plugin_id.clone()).into_host_context();
        // Kept before the call, so the callbacks of `initialize` itself reach a
        // serving host, and dropped again when it never ran.
        self.keep_context(plugin_id, server);
        match plugin.initialize(context, settings).await {
            Ok(()) => {
                // A plugin that starts is no longer down, so its critical hooks
                // block nothing again.
                if let Some(loaded) = self.loaded.write().get_mut(plugin_id) {
                    loaded.health = PluginHealth::Healthy;
                }
                // The watcher that reported the last crash has finished, so a
                // recovered plugin is watched again: a second crash after the
                // recovery is still noticed without waiting for the next call.
                self.watch_disconnect(&plugin);
            }
            Err(error) => {
                tracing::warn!(%error, plugin = %plugin_id, "the plugin did not start");
                // The plugin never took its context, so nothing is left serving
                // a host it does not hold.
                self.drop_context(plugin_id);
                self.mark_tripped(plugin_id, error.to_string());
            }
        }
    }

    /// Keeps the serving task of one plugin's context, ending the one it
    /// replaces.
    fn keep_context(&self, plugin_id: &PluginId, server: HostContextServerHandle) {
        if let Some(previous) = self
            .active_contexts
            .write()
            .insert(plugin_id.clone(), server)
        {
            drop(previous);
        }
    }

    /// Ends the serving task of one plugin's context, if it still has one.
    fn drop_context(&self, plugin_id: &PluginId) {
        drop(self.active_contexts.write().remove(plugin_id));
    }

    /// Watches one plugin for a crash: the moment it stops answering, its
    /// `critical` hooks fail closed instead of the host finding out on the next
    /// call to it.
    fn watch_disconnect(&self, plugin: &Arc<PluginHandle>) {
        let plugin_id = plugin.descriptor().id.clone();
        let closed = plugin.closed();
        let loaded = Arc::clone(&self.loaded);
        let watched = Arc::clone(plugin);
        let watched_id = plugin_id.clone();
        let watcher = tokio::spawn(async move {
            closed.await;
            let mut loaded = loaded.write();
            let Some(entry) = loaded.get_mut(&watched_id) else {
                return;
            };
            // A plugin registered again is a new instance, and its own watcher
            // reports on it.
            if !Arc::ptr_eq(&entry.plugin, &watched) || entry.health != PluginHealth::Healthy {
                return;
            }
            tracing::warn!(plugin = %watched_id, "the plugin stopped answering");
            entry.health = PluginHealth::Tripped {
                reason: "plugin disconnected".to_owned(),
            };
        });
        if let Some(previous) = self.watchers.write().insert(plugin_id, watcher) {
            previous.abort();
        }
    }

    /// Stops watching one plugin, as re-registering it does.
    fn stop_watching(&self, plugin_id: &PluginId) {
        if let Some(watcher) = self.watchers.write().remove(plugin_id) {
            watcher.abort();
        }
        self.drop_context(plugin_id);
    }

    async fn save_settings(
        &self,
        plugin_id: &PluginId,
        state: &StoredPluginState,
        approved_tools: Option<Vec<String>>,
        expected_revision: u64,
    ) -> KernelResult<u64> {
        let data = PluginSettingsData {
            enabled: state.enabled,
            settings: state.settings.clone(),
            approved_tools,
        };
        Ok(self
            .settings
            .put_plugin(plugin_id.clone(), expected_revision, data)
            .await?)
    }

    async fn save_meta(
        &self,
        plugin_id: &PluginId,
        meta: &PluginRuntimeMeta,
        expected_revision: u64,
    ) -> KernelResult<u64> {
        let revision = self
            .store
            .put_record(
                KIND_PLUGIN_RUNTIME_META,
                plugin_id.as_str(),
                expected_revision,
                meta,
                &now_iso8601(),
            )
            .await?;
        Ok(revision)
    }
}

impl Drop for PluginRegistry {
    fn drop(&mut self) {
        // Nothing outlives the registry: a watcher waiting on a plugin it no
        // longer serves, or a serving task it no longer needs, would keep the
        // process awake for nothing.
        for (_, watcher) in std::mem::take(self.watchers.get_mut()) {
            watcher.abort();
        }
        self.active_contexts.get_mut().clear();
    }
}

/// One refused action as the wire boundary reads it. A typed [`ActionError`]
/// keeps its meaning down the whole chain, even under `.context(...)`, so
/// `/v1/memories/{id}` still answers `404 not_found` or `409 changed_elsewhere`
/// rather than one flat `unavailable`.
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
pub(super) fn own_choice(plugin_id: &PluginId, choice_id: Option<&str>) -> Option<String> {
    choice_id?
        .strip_prefix(plugin_id.as_str())?
        .strip_prefix('/')
        .map(str::to_owned)
}

/// Text a prompt slot carries, when it says anything at all.
pub(super) fn non_empty(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.trim().is_empty())
}
