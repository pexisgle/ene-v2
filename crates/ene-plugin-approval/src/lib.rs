#![forbid(unsafe_code)]

//! The standard built-in approval Host plugin (`ene.approval`): the
//! Auto-First screening every external tool call passes before it runs.
//!
//! The plugin answers two hooks and one standard action set, and nothing
//! else ([work](docs/design/work.md) 3-2, [plugins](docs/design/plugins.md) 3):
//!
//! - `before_tool` (critical, so the kernel fails closed without it) decides
//!   one `FrozenCall` in three stages. [`rules`] holds the fast static stage:
//!   explicit rules, MCP presets, the calls that are never let straight
//!   through even inside an allowed scope, and the scopes an answer grants.
//!   [`decision`] holds the Auto decision model stage, which asks the
//!   `approval.decision` slot and degrades to a confirmation instead of a
//!   failure when the model does not answer.
//! - `after_tool` (advisory) records what ran in [`audit`], which also
//!   answers the `audit.list` action of the `audit.v1` action set.
//! - `on_history_erased` (advisory) drops the grants and classifications held
//!   in memory when the person resets this plugin's data, so
//!   `DELETE /v1/plugins/ene.approval/data` takes effect at once instead of at
//!   the next host restart.
//!
//! The plugin never stores conversation data: what it keeps are the person's
//! rules and grants, and the audit log, all in the `Settings` data class.

mod audit;
mod decision;
mod rules;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ene_domain::id::PluginId;
use ene_domain::safety::CallTarget;
use ene_domain::types::{LocalizedText, Modality};
use ene_plugin_abi::actions::{AUDIT_V1, audit_actions};
use ene_plugin_abi::descriptor::{HookEvent, HookSubscription, ModelSlotDecl, PluginDescriptor};
use ene_plugin_abi::hooks::{
    AfterToolInput, BeforeToolInput, BeforeToolVerdict, EraseScope, OnHistoryErasedInput,
};
use ene_plugin_abi::host::{BoxFuture, Extension, HostContext, HostPlugin};
use parking_lot::{Mutex, RwLock};
use serde_json::{Map, Value};

pub use decision::{ToolClass, classify_mcp_tool};

/// The id of the built-in approval plugin.
pub const PLUGIN_ID: &str = "ene.approval";

/// The model slot an approval question is asked through: the plugin's own
/// slot first, then the host's shared `decision` slot.
pub(crate) const DECISION_SLOT: &str = "approval.decision";

/// The time limit of the `before_tool` hook. The decision model is always
/// asked with a shorter limit, so its own slowness is never a plugin fault.
pub(crate) const BEFORE_TOOL_TIMEOUT_MS: u32 = 15_000;

/// The time limit of the `after_tool` hook, which only writes one audit entry.
pub(crate) const AFTER_TOOL_TIMEOUT_MS: u32 = 3_000;

/// The standard built-in approval plugin.
///
/// It holds the host callback surface once the host enables it, the parsed
/// settings, the scopes the person has allowed and the classification of the
/// MCP tools it has already met. Every one of them is shared behind a lock so
/// a call can read the current picture without copying the plugin.
#[derive(Debug, Default)]
pub struct ApprovalPlugin {
    host: HostCell,
    settings: RwLock<rules::Settings>,
    grants: RwLock<rules::Grants>,
    classes: RwLock<BTreeMap<String, ToolClass>>,
    audit: AuditState,
}

impl ApprovalPlugin {
    /// The standard built-in approval plugin, with the default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The host callback surface, once the host has enabled the plugin.
    fn host(&self) -> Option<Arc<dyn HostContext>> {
        self.host.get()
    }

    /// The settings this call is judged by, copied so no lock is held across
    /// the model call that follows.
    fn settings(&self) -> rules::Settings {
        self.settings.read().clone()
    }

    /// The audit log's bookkeeping, so an ordinary write costs no listing.
    pub(crate) fn audit(&self) -> &AuditState {
        &self.audit
    }

    /// Forgets everything held in memory: the plugin's own data was reset, so
    /// no grant or classification may outlive it.
    fn clear_memory(&self) {
        *self.grants.write() = rules::Grants::default();
        self.classes.write().clear();
        self.audit.reset();
    }
}

/// The bookkeeping that keeps one audit write free of a storage listing: how
/// many writes this plugin has made, and how many entries the log holds once
/// it has been counted.
#[derive(Debug, Default)]
pub(crate) struct AuditState {
    writes: AtomicUsize,
    entries: Mutex<Option<usize>>,
}

impl AuditState {
    /// Counts one write and answers the write number with the number of
    /// entries the log holds once the write landed, when that is known. The
    /// count is read and raised under one lock, so two concurrent writes can
    /// never both claim the same number of entries.
    pub(crate) fn note_write(&self) -> (usize, Option<usize>) {
        let writes = self.writes.fetch_add(1, Ordering::Relaxed) + 1;
        let mut entries = self.entries.lock();
        let held = entries.map(|known| known + 1);
        *entries = held;
        (writes, held)
    }

    /// Records how many entries the log holds after a prune.
    pub(crate) fn set_entries(&self, entries: usize) {
        *self.entries.lock() = Some(entries);
    }

    /// Forgets the count, so the next write lists the log again.
    pub(crate) fn forget(&self) {
        *self.entries.lock() = None;
    }

    /// Forgets the count of a log that was emptied by a data reset.
    pub(crate) fn reset(&self) {
        self.writes.store(0, Ordering::Relaxed);
        *self.entries.lock() = Some(0);
    }
}

/// The callback surface the host hands the plugin when it enables it.
///
/// A plugin the host has not enabled yet has no surface: it answers with a
/// confirmation instead of an allow, and records nothing.
#[derive(Default)]
struct HostCell(RwLock<Option<Arc<dyn HostContext>>>);

impl HostCell {
    fn attach(&self, context: Arc<dyn HostContext>) {
        *self.0.write() = Some(context);
    }

    fn detach(&self) {
        self.0.write().take();
    }

    fn get(&self) -> Option<Arc<dyn HostContext>> {
        self.0.read().clone()
    }
}

impl fmt::Debug for HostCell {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostCell")
            .field("attached", &self.0.read().is_some())
            .finish()
    }
}

impl HostPlugin for ApprovalPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        descriptor()
    }

    fn extension(&self) -> Option<&dyn Extension> {
        Some(self)
    }

    fn initialize(
        &self,
        context: Arc<dyn HostContext>,
        settings: Map<String, Value>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        self.host.attach(context);
        *self.settings.write() = rules::Settings::from_map(&settings);
        Box::pin(async move {
            self.load_grants().await;
            self.load_classes().await;
            Ok(())
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        self.host.detach();
        Box::pin(async { Ok(()) })
    }
}

impl Extension for ApprovalPlugin {
    fn before_tool(
        &self,
        input: BeforeToolInput,
    ) -> BoxFuture<'_, anyhow::Result<BeforeToolVerdict>> {
        Box::pin(rules::before_tool(self, input))
    }

    fn after_tool(&self, input: AfterToolInput) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(audit::after_tool(self, input))
    }

    fn on_history_erased(&self, input: OnHistoryErasedInput) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            // A plugin data reset drops this plugin's own stored keys, so the
            // grants and classifications held in memory must go with them;
            // a conversation erase keeps the person's settings, so it keeps
            // the grants a person allowed on purpose.
            if input.scope == EraseScope::All {
                self.clear_memory();
            }
            Ok(())
        })
    }

    fn invoke_action(&self, action: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
        let action = action.to_owned();
        Box::pin(async move { audit::invoke_action(self, &action, params).await })
    }
}

/// The single declaration the host registers at startup.
fn descriptor() -> PluginDescriptor {
    let mut descriptor = PluginDescriptor::new(
        PluginId::from(PLUGIN_ID),
        localized("承認", "Approval"),
        env!("CARGO_PKG_VERSION"),
        localized(
            "実行前の確認を最小限に抑える Auto-First の 3 段承認。",
            "Auto-First screening: static rules, then a decision model, then a confirmation.",
        ),
    );
    descriptor.settings = rules::setting_fields();
    descriptor.model_slots = vec![ModelSlotDecl {
        id: DECISION_SLOT.to_owned(),
        modality: Modality::Language,
        fallback: Some("decision".to_owned()),
        companion_overridable: false,
    }];
    descriptor.action_sets =
        BTreeMap::from([(AUDIT_V1.to_owned(), vec![audit_actions::LIST.to_owned()])]);
    descriptor.hooks = vec![
        HookSubscription {
            event: HookEvent::BeforeTool,
            kinds: Vec::new(),
            critical: true,
            priority: 100,
            timeout_ms: BEFORE_TOOL_TIMEOUT_MS,
        },
        HookSubscription {
            event: HookEvent::AfterTool,
            kinds: Vec::new(),
            critical: false,
            priority: 500,
            timeout_ms: AFTER_TOOL_TIMEOUT_MS,
        },
        HookSubscription {
            event: HookEvent::OnHistoryErased,
            kinds: Vec::new(),
            critical: false,
            priority: 500,
            timeout_ms: AFTER_TOOL_TIMEOUT_MS,
        },
    ];
    descriptor.stores_conversation_data = false;
    descriptor.stimulus_sources = false;
    descriptor
}

/// One text, in Japanese and English.
pub(crate) fn localized(ja: &str, en: &str) -> LocalizedText {
    LocalizedText::ByLocale(BTreeMap::from([
        ("ja".to_owned(), ja.to_owned()),
        ("en".to_owned(), en.to_owned()),
    ]))
}

/// What the call targets, named for a log line or a prompt.
pub(crate) fn target_name(target: &CallTarget) -> String {
    match target {
        CallTarget::Core => "core".to_owned(),
        CallTarget::Plugin { plugin_id } => format!("plugin:{plugin_id}"),
        CallTarget::Node { client_id } => format!("node:{client_id}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_descriptor_declares_the_three_hooks_and_the_audit_action() {
        let descriptor = ApprovalPlugin::new().descriptor();
        assert_eq!(
            descriptor.abi,
            ene_plugin_abi::descriptor::PLUGIN_ABI_VERSION
        );
        assert_eq!(descriptor.id, PluginId::from("ene.approval"));
        assert!(!descriptor.stores_conversation_data);
        assert!(!descriptor.stimulus_sources);
        assert_eq!(descriptor.hooks.len(), 3, "one hook per phase it answers");

        let before = &descriptor.hooks[0];
        assert_eq!(before.event, HookEvent::BeforeTool);
        assert!(before.critical, "the kernel fails closed without the gate");
        assert_eq!(before.priority, 100);
        assert_eq!(before.timeout_ms, 15_000);
        assert!(before.timeout_ms > 10_000, "the model gets less time");

        let after = &descriptor.hooks[1];
        assert_eq!(after.event, HookEvent::AfterTool);
        assert!(!after.critical, "an audit write never blocks a call");
        assert_eq!(after.timeout_ms, 3_000);

        let erased = &descriptor.hooks[2];
        assert_eq!(
            erased.event,
            HookEvent::OnHistoryErased,
            "a data reset clears the grants held in memory"
        );
        assert!(!erased.critical, "a reset never waits for this plugin");

        assert_eq!(
            descriptor.model_slots[0].id, "approval.decision",
            "the slot the decision model is asked through"
        );
        assert_eq!(descriptor.model_slots[0].modality, Modality::Language);
        assert_eq!(
            descriptor.model_slots[0].fallback.as_deref(),
            Some("decision")
        );
        assert!(!descriptor.model_slots[0].companion_overridable);

        assert_eq!(
            descriptor.action_sets.get(AUDIT_V1),
            Some(&vec!["audit.list".to_owned()])
        );
        assert!(
            descriptor.tools.is_empty(),
            "management stays off the table"
        );
        assert_eq!(descriptor.providers, Vec::new());
        assert_eq!(descriptor.work_harnesses, Vec::new());
    }

    #[test]
    fn every_declared_setting_carries_its_default() {
        let descriptor = ApprovalPlugin::new().descriptor();
        let keys: Vec<&str> = descriptor
            .settings
            .iter()
            .map(|field| field.key.as_str())
            .collect();
        assert_eq!(
            keys,
            vec![
                "mode",
                "policy_note",
                "decision_timeout_ms",
                "rules",
                "mcp_presets"
            ]
        );
        assert_eq!(
            descriptor.settings[0].default_value,
            Some(Value::from("auto"))
        );
        assert_eq!(
            descriptor.settings[2].default_value,
            Some(Value::from(10_000)),
            "the decision model gets ten seconds of the hook's fifteen"
        );
        let rules = &descriptor.settings[3];
        assert_eq!(rules.kind, ene_domain::settings::SettingType::List);
        let fields: Vec<&str> = rules
            .item_fields
            .iter()
            .map(|field| field.key.as_str())
            .collect();
        assert_eq!(fields, vec!["effect", "tool", "pattern", "scope"]);
        let presets = &descriptor.settings[4];
        let fields: Vec<&str> = presets
            .item_fields
            .iter()
            .map(|field| field.key.as_str())
            .collect();
        assert_eq!(fields, vec!["server", "preset"]);
    }

    #[test]
    fn a_target_is_named_by_what_it_reaches() {
        assert_eq!(target_name(&CallTarget::Core), "core");
        assert_eq!(
            target_name(&CallTarget::Plugin {
                plugin_id: PluginId::from("ene.approval"),
            }),
            "plugin:ene.approval"
        );
        assert_eq!(
            target_name(&CallTarget::Node {
                client_id: ene_domain::id::ClientId::from("desk-01"),
            }),
            "node:desk-01"
        );
    }

    #[test]
    fn a_plugin_without_a_host_answers_no_hook_yet() {
        let plugin = ApprovalPlugin::new();
        assert!(plugin.host().is_none());
        assert!(plugin.extension().is_some(), "the hooks are always offered");
        assert_eq!(plugin.settings().mode, rules::Mode::Auto);
    }
}
