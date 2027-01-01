//! The administration surface: provider connections and model assignments, the
//! host-wide settings, usage, backups, and the plugin registry's public
//! operations, plus the tool safety pipeline.

use super::{
    Kernel,
    history::{erase_outcome, plugins_left},
};
use crate::{
    error::{KernelError, KernelResult},
    models::{
        StoredConnection, StoredModelAssignment, delete_connection, list_connections,
        list_connections_versioned, list_model_assignments, list_model_assignments_versioned,
        put_connection, put_model_assignments, query_usage,
    },
    plugins::{BeforeToolDecision, PluginView},
    settings,
};
use ene_domain::{
    id::{CompanionId, ConnectionId, PluginId},
    safety::{FrozenCall, ToolApprovalContext},
};
use ene_plugin_abi::host::{PluginHandle, ProviderProbeResult};
use ene_plugin_abi::model::ProviderModelInfo;
use ene_protocol::http::{HostSettingsView, PutHostSettingsRequest};
use ene_store::{records::VersionedRecord, usage::UsageRow};
use serde_json::Value;
use std::{path::Path, sync::Arc};
use tokio_util::sync::CancellationToken;

use super::PluginConfig;

impl Kernel {
    /// Every provider connection, in id order.
    pub fn list_connections(&self) -> Vec<StoredConnection> {
        list_connections(&self.inner.settings)
    }

    /// Every provider connection together with its optimistic-lock revision.
    pub fn list_connections_versioned(&self) -> Vec<VersionedRecord<StoredConnection>> {
        list_connections_versioned(&self.inner.settings)
    }

    /// Writes one connection, keeping its secret out of the settings file.
    pub async fn put_connection(
        &self,
        connection: StoredConnection,
        secret: Option<&str>,
        expected_revision: u64,
    ) -> KernelResult<u64> {
        put_connection(
            &self.inner.settings,
            &self.inner.secrets,
            &connection,
            secret,
            expected_revision,
        )
        .await
    }

    /// Removes a connection and its secret.
    pub async fn delete_connection(&self, connection_id: &ConnectionId) -> KernelResult<()> {
        delete_connection(&self.inner.settings, &self.inner.secrets, connection_id).await
    }

    /// Asks one connection whether it answers.
    pub async fn probe_connection(
        &self,
        connection_id: &ConnectionId,
    ) -> KernelResult<ProviderProbeResult> {
        self.inner.router.probe(connection_id).await
    }

    /// The models one connection offers.
    pub async fn list_provider_models(
        &self,
        connection_id: &ConnectionId,
    ) -> KernelResult<Vec<ProviderModelInfo>> {
        self.inner.router.list_models(connection_id).await
    }

    /// Every model assignment, in key order.
    pub fn list_model_assignments(&self) -> Vec<StoredModelAssignment> {
        list_model_assignments(&self.inner.settings)
    }

    /// Every model assignment together with its optimistic-lock revision.
    pub fn list_model_assignments_versioned(&self) -> Vec<VersionedRecord<StoredModelAssignment>> {
        list_model_assignments_versioned(&self.inner.settings)
    }

    /// Replaces the assignments with exactly these, each with the revision it
    /// was edited from; one stale revision refuses the whole save and changes
    /// nothing.
    pub async fn put_model_assignments(
        &self,
        assignments: Vec<(StoredModelAssignment, u64)>,
    ) -> KernelResult<()> {
        put_model_assignments(&self.inner.settings, &assignments).await
    }

    /// The daily usage rows in one day range.
    pub async fn query_usage(
        &self,
        from_day: Option<&str>,
        to_day: Option<&str>,
    ) -> KernelResult<Vec<UsageRow>> {
        query_usage(&self.inner.store, from_day, to_day).await
    }

    /// The host-wide settings, with the revision a save must base on.
    pub fn host_settings(&self) -> HostSettingsView {
        settings::view(&self.inner.settings)
    }

    /// Saves the host-wide settings. An unknown IANA timezone is refused by
    /// name, and a save based on a revision that has moved since is refused
    /// rather than applied over the change it missed.
    pub async fn put_host_settings(
        &self,
        request: PutHostSettingsRequest,
    ) -> KernelResult<HostSettingsView> {
        settings::save(&self.inner.settings, request).await
    }

    /// Writes one consistent copy of the whole database to `dest`, answering
    /// how many bytes it wrote. The host keeps serving while it runs.
    pub async fn backup_database(&self, dest: &Path) -> KernelResult<u64> {
        Ok(self.inner.store.backup_to(dest).await?)
    }

    /// Registers one plugin. A bundled plugin starts with its `head_pinned`
    /// tools approved; an external one waits for the person.
    pub async fn register_plugin(
        &self,
        plugin: Arc<PluginHandle>,
        bundled: bool,
    ) -> KernelResult<PluginId> {
        self.inner.plugins.register(plugin, bundled).await
    }

    /// Records that a plugin failed to load this run so settings views and
    /// fail-closed diagnostics surface the exact reason.
    pub fn record_plugin_load_failure(&self, plugin_id: PluginId, reason: impl Into<String>) {
        self.inner.plugins.record_load_failure(plugin_id, reason);
    }

    /// Runs one typed standard resource route (`/v1/memories`, `/v1/mind`,
    /// `/v1/skills`, `/v1/schedules`, `/v1/audit`) against the plugin that
    /// declares its `action_sets`. No enabled plugin behind a page is
    /// `409 plugin_disabled`, never an empty list.
    pub async fn dispatch_action_set(
        &self,
        set: &str,
        action: &str,
        params: Value,
    ) -> KernelResult<Value> {
        self.inner
            .plugins
            .invoke_action_set(set, action, params)
            .await
    }

    /// Every plugin and the state the person gave it.
    pub fn list_plugins(&self) -> Vec<PluginView> {
        self.inner.plugins.views()
    }

    /// Applies new plugin settings and the on/off switch. When
    /// `expected_revision` is `Some(rev)`, the write checks it atomically inside
    /// SQLite and fails with `changed_elsewhere` if the stored revision moved.
    pub async fn configure_plugin(
        &self,
        plugin_id: &PluginId,
        config: PluginConfig,
        expected_revision: Option<u64>,
    ) -> KernelResult<u64> {
        self.inner
            .plugins
            .configure(
                plugin_id,
                config.settings,
                config.enabled,
                config.approved_tools,
                expected_revision,
            )
            .await
    }

    /// Runs one `POST /v1/plugins/{id}/action` action.
    pub async fn invoke_plugin_action(
        &self,
        plugin_id: &PluginId,
        action: &str,
        params: Value,
    ) -> KernelResult<Value> {
        self.inner
            .plugins
            .invoke_action(plugin_id, action, params)
            .await
    }

    /// Erases one plugin's own data and tells that plugin about it. With a
    /// companion, only its conversation data is announced: the plugin's KV and
    /// folder have no companion column, so wiping them would erase the other
    /// companions' data too.
    pub async fn erase_plugin_data(
        &self,
        plugin_id: &PluginId,
        companion_id: Option<&CompanionId>,
    ) -> KernelResult<()> {
        if !self.inner.plugins.knows(plugin_id) {
            return Err(KernelError::not_found(format!("plugin {plugin_id}")));
        }
        let input = match companion_id {
            Some(companion_id) => ene_plugin_abi::hooks::OnHistoryErasedInput {
                scope: ene_plugin_abi::hooks::EraseScope::Conversation,
                companion_id: Some(companion_id.clone()),
            },
            None => {
                self.inner.plugins.erase_data(plugin_id).await?;
                ene_plugin_abi::hooks::OnHistoryErasedInput {
                    scope: ene_plugin_abi::hooks::EraseScope::All,
                    companion_id: None,
                }
            }
        };
        let unfinished = self
            .inner
            .plugins
            .run_on_history_erased(Some(plugin_id), &input, &CancellationToken::new())
            .await;
        erase_outcome(
            &format!("{plugin_id} data is gone"),
            &plugins_left(&unfinished),
        )
    }

    /// Runs the tool safety pipeline for one frozen call.
    pub async fn evaluate_before_tool(
        &self,
        call: &FrozenCall,
        approval: &ToolApprovalContext,
    ) -> KernelResult<BeforeToolDecision> {
        Ok(self
            .inner
            .plugins
            .run_before_tool(call, approval, &CancellationToken::new())
            .await)
    }
}

pub(super) fn plugin_list(plugins: &[PluginId]) -> String {
    plugins
        .iter()
        .map(PluginId::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}
