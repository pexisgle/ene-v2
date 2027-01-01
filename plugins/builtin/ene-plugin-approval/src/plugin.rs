//! The plugin itself: `ApprovalPlugin`, the factory that starts one
//! `ApprovalSession` per set of settings, the [`HostPlugin`] and [`Extension`]
//! implementations, and the descriptor that declares its hooks and settings.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ene_domain::id::PluginId;
use ene_domain::types::{LocalizedText, Modality};
use ene_plugin_abi::actions::{AUDIT_V1, audit_actions};
use ene_plugin_abi::descriptor::{HookEvent, HookSubscription, ModelSlotDecl, PluginDescriptor};
use ene_plugin_abi::hooks::{
    AfterToolInput, BeforeToolInput, BeforeToolVerdict, EraseScope, OnHistoryErasedInput,
};
use ene_plugin_abi::host::{
    ActionRpcError, Extension, HostContext, HostPlugin, RpcError, SessionExports,
};
use parking_lot::Mutex;
use serde_json::{Map, Value};

use crate::audit;
use crate::policy::grants::Grants;
use crate::policy::rules;
use crate::settings::{self, Settings};
use crate::{AFTER_TOOL_TIMEOUT_MS, BEFORE_TOOL_TIMEOUT_MS, DECISION_SLOT, PLUGIN_ID};

/// The approval Host plugin: the factory that starts one session per set of
/// settings.
///
/// It holds only what must outlive a session: the work-session grants, shared
/// into every session it starts, so a settings reload never drops a scope the
/// person allowed for the work at hand.
#[derive(Debug, Default)]
pub struct ApprovalPlugin {
    grants: Arc<Mutex<Grants>>,
}

impl ApprovalPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts one session directly, the same way [`HostPlugin::start`] does, so
    /// a test drives the session itself instead of the wire.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the host hands the settings map by value and the session keeps what it decodes from it"
    )]
    #[must_use]
    pub fn start_session(
        &self,
        host: HostContext,
        settings: Map<String, Value>,
    ) -> ApprovalSession {
        ApprovalSession {
            host,
            settings: Settings::from_map(&settings),
            grants: Arc::clone(&self.grants),
            writes: AtomicUsize::new(0),
        }
    }
}

impl HostPlugin for ApprovalPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        descriptor()
    }

    fn start(
        &self,
        context: HostContext,
        settings: Map<String, Value>,
    ) -> impl std::future::Future<Output = Result<SessionExports, RpcError>> + Send {
        let session = self.start_session(context, settings);
        std::future::ready(Ok(SessionExports::new().extension(Arc::new(session))))
    }
}

/// One started session: the host surface it reaches, the settings it was
/// started with, the grants shared with the factory, and the count of audit
/// writes that decides when the log is pruned.
pub struct ApprovalSession {
    host: HostContext,
    settings: Settings,
    pub(crate) grants: Arc<Mutex<Grants>>,
    writes: AtomicUsize,
}

impl ApprovalSession {
    /// The host callback surface this session was started with.
    pub(crate) fn host(&self) -> &HostContext {
        &self.host
    }

    /// The settings this session was started with.
    pub(crate) fn settings(&self) -> &Settings {
        &self.settings
    }

    pub(crate) fn note_write(&self) -> bool {
        let writes = self.writes.fetch_add(1, Ordering::Relaxed) + 1;
        writes == 1 || writes.is_multiple_of(audit::PRUNE_EVERY)
    }
}

impl std::fmt::Debug for ApprovalSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ApprovalSession")
    }
}

impl Extension for ApprovalSession {
    async fn before_tool(&self, input: BeforeToolInput) -> Result<BeforeToolVerdict, RpcError> {
        Ok(rules::before_tool(self, input).await?)
    }

    async fn after_tool(&self, input: AfterToolInput) -> Result<(), RpcError> {
        Ok(audit::after_tool(self, input).await?)
    }

    async fn on_history_erased(&self, input: OnHistoryErasedInput) -> Result<(), RpcError> {
        // A plugin data reset drops this plugin's own stored keys, so the
        // scopes held for the work at hand and the count of a log that is
        // gone must go with them; a conversation erase keeps both.
        if input.scope == EraseScope::All {
            *self.grants.lock() = Grants::default();
            self.writes.store(0, Ordering::Relaxed);
        }
        Ok(())
    }

    async fn invoke_action(&self, action: String, params: Value) -> Result<Value, ActionRpcError> {
        Ok(audit::invoke_action(self, &action, params).await?)
    }
}

fn descriptor() -> PluginDescriptor {
    let mut descriptor = PluginDescriptor::new(
        PluginId::from(PLUGIN_ID),
        LocalizedText::ja_en("承認", "Approval"),
        env!("CARGO_PKG_VERSION"),
        LocalizedText::ja_en(
            "実行前の確認を最小限に抑える Auto-First の 3 段承認。",
            "Auto-First screening: static rules, then a decision model, then a confirmation.",
        ),
    );
    descriptor.settings = settings::setting_fields();
    descriptor.model_slots = vec![ModelSlotDecl {
        id: DECISION_SLOT.to_owned(),
        modality: Modality::Language,
        fallback: Some("decision".to_owned()),
        companion_overridable: false,
    }];
    descriptor.action_sets =
        BTreeMap::from([(AUDIT_V1.to_owned(), vec![audit_actions::LIST.to_owned()])]);
    descriptor.hooks = vec![
        HookSubscription::critical(HookEvent::BeforeTool, BEFORE_TOOL_TIMEOUT_MS),
        HookSubscription::advisory(HookEvent::AfterTool, AFTER_TOOL_TIMEOUT_MS).with_priority(500),
        HookSubscription::advisory(HookEvent::OnHistoryErased, AFTER_TOOL_TIMEOUT_MS)
            .with_priority(500),
    ];
    descriptor.stores_conversation_data = false;
    descriptor.stimulus_sources = false;
    descriptor
}
