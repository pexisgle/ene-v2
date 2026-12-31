//! The state one plugin is held in: what the person saved, what this run
//! loaded, and the internal runtime metadata the fail-closed hooks read while
//! a plugin is off or failed to load.

use ene_domain::{
    id::PluginId,
    safety::{Answerer, InteractionChoice},
    types::LocalizedText,
};
use ene_plugin_abi::{
    descriptor::{HookEvent, HookSubscription, PluginDescriptor},
    host::HostPlugin,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::Arc;

/// The `records` kind of one plugin's internal runtime metadata (critical hooks,
/// previously seen bundled tools, and conversation-data flag). Human-facing
/// settings (`enabled`, `settings`, `approved_tools`) live in [`SettingsStore`].
///
/// [`SettingsStore`]: ene_store::SettingsStore
pub const KIND_PLUGIN_RUNTIME_META: &str = "plugin_runtime_meta";

/// Internal runtime metadata cached in SQLite so fail-closed critical hooks and
/// offline history erasure still work when a plugin fails to load.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PluginRuntimeMeta {
    #[serde(default)]
    pub(super) met_tools: Vec<String>,
    #[serde(default)]
    pub(super) bundled_approved_tools: Vec<String>,
    #[serde(default)]
    pub(super) critical_hooks: Vec<HookEvent>,
    #[serde(default = "keeps_conversation_data")]
    pub(super) stores_conversation_data: bool,
}

impl Default for PluginRuntimeMeta {
    fn default() -> Self {
        Self {
            met_tools: Vec::new(),
            bundled_approved_tools: Vec::new(),
            critical_hooks: Vec::new(),
            stores_conversation_data: keeps_conversation_data(),
        }
    }
}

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
    /// A bundled plugin is approved once, the first time its tool is seen, so
    /// what the person removes stays removed across a restart. A record written
    /// before this list existed approves its tools one last time.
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
    pub(super) fn first_install() -> Self {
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

/// One plugin this run holds, with its declaration and health.
#[derive(Clone)]
pub(super) struct LoadedPlugin {
    pub(super) plugin: Arc<dyn HostPlugin>,
    pub(super) descriptor: PluginDescriptor,
    pub(super) health: PluginHealth,
}

/// One hook the registry will run.
#[derive(Clone)]
pub(super) struct HookRun {
    pub(super) plugin_id: PluginId,
    pub(super) subscription: HookSubscription,
    pub(super) plugin: Arc<dyn HostPlugin>,
}

/// One plugin as the registry holds it: the state the person left it in, and the
/// instance this run loaded, if any.
pub(super) struct PluginSlot {
    pub(super) id: PluginId,
    pub(super) saved: Arc<(StoredPluginState, u64)>,
    pub(super) loaded: Option<LoadedPlugin>,
}

impl PluginSlot {
    /// The loaded plugin, while the person has it on and it is answering.
    pub(super) fn running(&self) -> Option<&LoadedPlugin> {
        self.loaded
            .as_ref()
            .filter(|plugin| self.saved.0.enabled && plugin.health == PluginHealth::Healthy)
    }

    /// The subscription this plugin runs for `event`, when it runs at all.
    pub(super) fn hook(&self, event: HookEvent) -> Option<HookRun> {
        let plugin = self.running()?;
        Some(HookRun {
            plugin_id: self.id.clone(),
            subscription: plugin
                .descriptor
                .hooks
                .iter()
                .find(|hook| hook.event == event)?
                .clone(),
            plugin: plugin.plugin.clone(),
        })
    }
}

/// The `SecretStore` account holding one plugin's secret settings map (JSON).
pub(super) fn plugin_secret_slot(plugin_id: &PluginId) -> String {
    format!("plugin.{plugin_id}.secrets")
}
