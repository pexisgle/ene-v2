//! The single `PluginDescriptor` every Host plugin declares at startup.
//!
//! A built-in plugin (`plugins/builtin/ene-plugin-*`) builds its descriptor in code
//! and is wired in-process by `apps/ene-host` ([plugins](docs/design/plugins.md)
//! 5-2).

use ene_domain::id::PluginId;
use ene_domain::safety::StimulusKind;
use ene_domain::settings::SettingField;
use ene_domain::types::{LocalizedText, Modality, ToolDef};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One hook a plugin subscribes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    /// A stimulus reached the attention layer.
    OnStimulus,
    /// A dialogue turn's (or work session's) prompt is being built.
    BeforeTurn,
    /// A work session is about to run an external tool.
    BeforeTool,
    /// A tool run finished (notification only).
    AfterTool,
    /// Background conversation compaction ran, in parallel with the core
    /// summary.
    OnCompact,
    /// History was erased or the plugin's data was reset.
    OnHistoryErased,
    /// A companion was deleted.
    OnCompanionDeleted,
}

/// One hook subscription inside a [`PluginDescriptor`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookSubscription {
    pub event: HookEvent,
    /// For `on_stimulus`: only the stimulus kinds to invoke the hook for.
    /// Empty subscribes to every kind.
    pub kinds: Vec<StimulusKind>,
    /// A `critical` hook of an enabled plugin blocks the call while the
    /// plugin is down (fail-closed); an advisory one only logs a warning.
    pub critical: bool,
    /// Hooks run by ascending `priority`, then by plugin id.
    pub priority: i32,
    pub timeout_ms: u32,
}

impl HookSubscription {
    /// A subscription that may only log a warning when it fails or the plugin is
    /// down, hearing every stimulus kind, at the neutral priority.
    #[must_use]
    pub fn advisory(event: HookEvent, timeout_ms: u32) -> Self {
        Self::hearing(event, timeout_ms, false)
    }

    /// A subscription whose failure blocks the call while the plugin is enabled:
    /// the host fails closed rather than running what the hook never saw.
    #[must_use]
    pub fn critical(event: HookEvent, timeout_ms: u32) -> Self {
        Self::hearing(event, timeout_ms, true)
    }

    /// Subscribes to `kinds` of stimulus only; empty keeps every kind.
    #[must_use]
    pub fn with_kinds(mut self, kinds: Vec<StimulusKind>) -> Self {
        self.kinds = kinds;
        self
    }

    /// Sets where this hook runs in the chain: ascending, before the plugin id
    /// decides a tie.
    #[must_use]
    pub fn with_priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    fn hearing(event: HookEvent, timeout_ms: u32, critical: bool) -> Self {
        Self {
            event,
            kinds: Vec::new(),
            critical,
            priority: 100,
            timeout_ms,
        }
    }
}

/// One model use slot a plugin declares (`model_slots`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelSlotDecl {
    /// The slot id, e.g. `approval.decision`.
    pub id: String,
    pub modality: Modality,
    /// The next slot to try when this one is unassigned, e.g. `decision`.
    pub fallback: Option<String>,
    /// Whether a companion may override the assignment.
    pub companion_overridable: bool,
}

/// One provider type a plugin offers (`providers`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderDecl {
    pub id: String,
    pub label: LocalizedText,
    pub modalities: Vec<Modality>,
    /// The connection-layer settings this provider type declares.
    pub settings: Vec<SettingField>,
}

/// Which side of a history erase a stored value belongs to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataClass {
    /// Derived from conversation: removed by a history erase.
    #[default]
    Conversation,
    /// Settings-like data (schedules, approval rules, audit logs): kept.
    Settings,
}

/// The single declaration every Host plugin makes at startup. The host owns
/// the registry in memory and never rescans disk per call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginDescriptor {
    pub id: PluginId,
    pub name: LocalizedText,
    pub version: String,
    pub description: LocalizedText,
    pub settings: Vec<SettingField>,
    pub model_slots: Vec<ModelSlotDecl>,
    /// Standard action set id -> the action names the plugin implements.
    pub action_sets: BTreeMap<String, Vec<String>>,
    pub hooks: Vec<HookSubscription>,
    pub tools: Vec<ToolDef>,
    pub providers: Vec<ProviderDecl>,
    /// Whether the plugin emits stimuli on its own (e.g. schedules).
    pub stimulus_sources: bool,
    /// Whether the plugin stores conversation-derived data; `false` takes it
    /// out of history erases.
    pub stores_conversation_data: bool,
}

impl PluginDescriptor {
    /// A descriptor at the current ABI version with every declaration empty.
    pub fn new(
        id: PluginId,
        name: LocalizedText,
        version: &str,
        description: LocalizedText,
    ) -> Self {
        Self {
            id,
            name,
            version: version.to_owned(),
            description,
            settings: Vec::new(),
            model_slots: Vec::new(),
            action_sets: BTreeMap::new(),
            hooks: Vec::new(),
            tools: Vec::new(),
            providers: Vec::new(),
            stimulus_sources: false,
            stores_conversation_data: true,
        }
    }
}
