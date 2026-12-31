//! The plugin itself: `ApprovalPlugin`, its `HostPlugin` and `Extension`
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
use ene_plugin_abi::host::{BoxFuture, Extension, HostContext, HostPlugin, HostSlot};
use parking_lot::{Mutex, RwLock};
use serde_json::{Map, Value};

use crate::audit;
use crate::policy::grants::Grants;
use crate::policy::rules;
use crate::settings::{self, Settings};
use crate::{AFTER_TOOL_TIMEOUT_MS, BEFORE_TOOL_TIMEOUT_MS, DECISION_SLOT, PLUGIN_ID};

#[derive(Debug, Default)]
pub struct ApprovalPlugin {
    host: HostSlot,
    settings: RwLock<Settings>,
    pub(crate) grants: Mutex<Grants>,
    writes: AtomicUsize,
}

impl ApprovalPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn host(&self) -> anyhow::Result<Arc<dyn HostContext>> {
        self.host.get()
    }

    pub(crate) fn settings(&self) -> Settings {
        self.settings.read().clone()
    }

    pub(crate) fn note_write(&self) -> bool {
        let writes = self.writes.fetch_add(1, Ordering::Relaxed) + 1;
        writes == 1 || writes.is_multiple_of(audit::PRUNE_EVERY)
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
        self.host.set(context);
        *self.settings.write() = Settings::from_map(&settings);
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        self.host.clear();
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
            // scopes held for the work at hand and the count of a log that is
            // gone must go with them; a conversation erase keeps both.
            if input.scope == EraseScope::All {
                *self.grants.lock() = Grants::default();
                self.writes.store(0, Ordering::Relaxed);
            }
            Ok(())
        })
    }

    fn invoke_action(&self, action: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
        let action = action.to_owned();
        Box::pin(async move { audit::invoke_action(self, &action, params).await })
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
