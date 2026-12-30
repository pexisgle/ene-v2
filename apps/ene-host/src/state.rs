#![forbid(unsafe_code)]

//! What the transport remembers besides the kernel: who is connected on which
//! socket, and the views the HTTP and WebSocket layers share.
//!
//! The kernel owns the dialogue state. This module keeps the open Control WS
//! sessions, the pending disconnect grace timers, and a counter the settings
//! screen uses as `host_version`.

use crate::auth::{AuthPrincipal, AuthStore, HostGuard};
use crate::blobs::{AvatarStore, BlobStore};
use crate::error::ApiResult;
use crate::server::{HostConfig, LOCAL_CLIENT_ID};
use ene_domain::id::{ClientId, CompanionId};
use ene_domain::settings::redact_secrets;
use ene_domain::types::ClientRole;
use ene_host_kernel::{
    Kernel, PluginView, Subscription, chat_payload,
    models::{KIND_CONNECTION, KIND_MODEL_ASSIGNMENT, StoredConnection, StoredModelAssignment},
};
use ene_protocol::control::{
    CompanionState, ConnectionCheckView, ConnectionRecordView, ModelAssignmentEntry, NodeState,
    PluginSettingsView, ServerControlMessage, StateSettingsPayload, StateSnapshotPayload,
};
use parking_lot::RwLock;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio_util::sync::CancellationToken;

/// The `records` kind one connection check is kept under.
pub const KIND_CONNECTION_CHECK: &str = "connection_check";

/// How many sockets may sit in the `hello` handshake at once.
pub const MAX_PENDING_HANDSHAKES: usize = 32;

/// One open Control WS session.
#[derive(Clone, Debug)]
pub struct Connection {
    /// The device the token is bound to.
    pub client_id: ClientId,
    /// The roles this session declared.
    pub roles: Vec<ClientRole>,
    /// The session id this connection was given, fresh on every connect.
    pub session_id: String,
    /// Cancelled when the Control WS ends.
    pub closed: CancellationToken,
}

/// The Control WS sessions this host currently holds, and the pending
/// disconnect grace timer of every device whose socket already left.
#[derive(Clone, Debug, Default)]
pub struct Connections {
    devices: Arc<RwLock<BTreeMap<ClientId, Slot>>>,
}

/// What the registry holds for one device.
#[derive(Clone, Debug, Default)]
struct Slot {
    /// Its open session, when one is connected.
    open: Option<Connection>,
    /// The timer that vacates the device unless it reconnects.
    grace: Option<CancellationToken>,
}

impl Connections {
    /// Registers (or replaces) one session and answers the token it watches.
    ///
    /// A device that reconnects replaces its previous session: that session's
    /// token is cancelled here, so its Control WS closes with `4004`
    /// (`docs/api.md` 3-1, `CLOSE_REPLACED`). A pending disconnect grace timer
    /// for the same device is cancelled too.
    pub fn open(&self, connection: Connection) -> CancellationToken {
        let closed = connection.closed.clone();
        let mut devices = self.devices.write();
        let slot = devices.entry(connection.client_id.clone()).or_default();
        if let Some(previous) = slot.open.replace(connection) {
            previous.closed.cancel();
        }
        if let Some(grace) = slot.grace.take() {
            grace.cancel();
        }
        closed
    }

    /// Arms a disconnect grace timer for `client_id`, cancelling any previous.
    ///
    /// The answer is the timer's own token: replacing it cancels this one, so a
    /// timer that wakes late can never vacate a device that came back.
    pub fn start_grace(&self, client_id: &ClientId) -> CancellationToken {
        let token = CancellationToken::new();
        let mut devices = self.devices.write();
        let slot = devices.entry(client_id.clone()).or_default();
        if let Some(previous) = slot.grace.replace(token.clone()) {
            previous.cancel();
        }
        token
    }

    /// Forgets the grace timer that has run out.
    pub fn finish_grace(&self, client_id: &ClientId) {
        if let Some(slot) = self.devices.write().get_mut(client_id) {
            slot.grace = None;
        }
    }

    /// Cancels any pending disconnect grace timer for `client_id`.
    pub fn cancel_grace(&self, client_id: &ClientId) {
        if let Some(grace) = self
            .devices
            .write()
            .get_mut(client_id)
            .and_then(|slot| slot.grace.take())
        {
            grace.cancel();
        }
    }

    /// Replaces the roles one open session declared.
    pub fn set_roles(&self, client_id: &ClientId, roles: Vec<ClientRole>) {
        if let Some(connection) = self
            .devices
            .write()
            .get_mut(client_id)
            .and_then(|slot| slot.open.as_mut())
        {
            connection.roles = roles;
        }
    }

    /// Forgets one session and any grace timer, closing both.
    pub fn close(&self, client_id: &ClientId) {
        let mut devices = self.devices.write();
        let Some(slot) = devices.get_mut(client_id) else {
            return;
        };
        if let Some(connection) = slot.open.take() {
            connection.closed.cancel();
        }
        if let Some(grace) = slot.grace.take() {
            grace.cancel();
        }
    }

    /// Forgets one session only while it is still the one `session_id` names.
    ///
    /// A session that closes after a newer connection of the same device took
    /// its place must neither remove nor cancel that newer one, so the caller is
    /// told whether it was still the current holder.
    pub fn close_session(&self, client_id: &ClientId, session_id: &str) -> bool {
        let mut devices = self.devices.write();
        let Some(slot) = devices.get_mut(client_id) else {
            return false;
        };
        let current = slot
            .open
            .as_ref()
            .is_some_and(|connection| connection.session_id == session_id);
        if !current {
            return false;
        }
        if let Some(connection) = slot.open.take() {
            connection.closed.cancel();
        }
        true
    }

    /// Whether one session still holds the `node` role.
    fn is_node(&self, client_id: &ClientId) -> bool {
        self.devices
            .read()
            .get(client_id)
            .and_then(|slot| slot.open.as_ref())
            .is_some_and(|connection| connection.roles.contains(&ClientRole::Node))
    }
}

/// Which area of the saved state one change touched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Area {
    /// Connections, assignments, plugins and connection checks.
    Settings,
    /// The companion list.
    Companions,
    /// The paired nodes.
    Nodes,
}

/// Everything the transport layer shares.
#[derive(Debug)]
pub struct HostState {
    /// The microkernel this host wires.
    pub kernel: Kernel,
    /// The core database, for the rows the kernel does not expose as views.
    pub store: ene_store::CoreStore,
    /// Device tokens and pairing applications.
    pub auth: AuthStore,
    /// Short-lived binaries. The same store is the kernel's
    /// [`BlobReader`](ene_plugin_abi::host::BlobReader), so the model router reads
    /// the bytes a client uploaded through `POST /v1/blobs`.
    pub blobs: Arc<BlobStore>,
    /// Content-addressed avatars.
    pub avatars: AvatarStore,
    /// The `Host` / `Origin` / CORS rules.
    pub guard: HostGuard,
    /// The client id this device's own token is bound to, which the routes that
    /// need the person's own authority compare against.
    pub local_client_id: ClientId,
    /// The Control WS sessions.
    pub connections: Connections,
    /// Bounds how many sockets may wait for their `hello` at once, so an
    /// unauthenticated flood cannot hold one task and one socket each.
    pub handshakes: Arc<tokio::sync::Semaphore>,
    /// Held while a session is opened or closed together with the kernel, so
    /// the clean-up of an old socket never unregisters a newer one.
    pub sessions: tokio::sync::Mutex<()>,
    /// Cancelled when the host stops serving, so every open socket closes with
    /// `1012` (`docs/api.md` 3-1, `CLOSE_SERVICE_RESTART`).
    pub shutdown: CancellationToken,
    /// How long a disconnected client's residency and node entry stay alive
    /// waiting for a reconnect (`docs/api.md` 3-3).
    pub disconnect_grace: std::time::Duration,
    version: AtomicU64,
    /// Held while one area is announced, so an older frame never follows a
    /// newer one.
    announcing: tokio::sync::Mutex<()>,
}

impl HostState {
    /// The state over one wired kernel, the host's own folders and its rules.
    ///
    /// `blobs` is the store the kernel's plugins read through, so the bytes a
    /// client uploads are the bytes a plugin is handed.
    pub fn new(
        kernel: Kernel,
        store: ene_store::CoreStore,
        config: &HostConfig,
        blobs: Arc<BlobStore>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            auth: AuthStore::with_token_dir(store.clone(), &config.runtime_dir),
            avatars: AvatarStore::new(&config.state_dir),
            blobs,
            kernel,
            store,
            guard: HostGuard::new(config.allowed_hosts.clone(), config.allowed_origins.clone()),
            local_client_id: ClientId::from(LOCAL_CLIENT_ID),
            connections: Connections::default(),
            handshakes: Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_HANDSHAKES)),
            sessions: tokio::sync::Mutex::new(()),
            shutdown,
            disconnect_grace: config.disconnect_grace,
            version: AtomicU64::new(1),
            announcing: tokio::sync::Mutex::new(()),
        }
    }

    /// Whether this principal is the person's own device, rather than a paired
    /// phone or laptop: the two routes that act with local authority (the online
    /// backup and turning `ene.approval` off) require it.
    pub fn is_local(&self, principal: &AuthPrincipal) -> bool {
        principal.client_id == self.local_client_id
    }

    /// Marks the saved state one generation newer and tells every connection
    /// that `area` changed as a whole frame.
    ///
    /// Both happen under one lock, so a frame built from older rows can never
    /// arrive after a newer one.
    pub async fn announce(&self, area: Area) {
        let _ordered = self.announcing.lock().await;
        self.version.fetch_add(1, Ordering::Relaxed);
        let message = match area {
            Area::Settings => self
                .settings()
                .await
                .map(|settings| ServerControlMessage::StateSettings(Box::new(settings))),
            Area::Companions => self
                .companions()
                .await
                .map(|companions| ServerControlMessage::StateCompanions { companions }),
            Area::Nodes => self
                .nodes()
                .await
                .map(|nodes| ServerControlMessage::StateNodes { nodes }),
        };
        match message {
            Ok(message) => self.kernel.notify(message),
            Err(error) => tracing::warn!(%error, "the changed area could not be announced"),
        }
    }

    /// One page of a companion's timeline, or of the person's master log, as
    /// the live `chat.message` frames name it.
    pub async fn history(
        &self,
        companion_id: Option<&CompanionId>,
        before_seq: Option<i64>,
        after_seq: Option<i64>,
        limit: u32,
    ) -> ApiResult<ene_protocol::http::HistoryResponse> {
        let page = self
            .store
            .list_history(companion_id, before_seq, after_seq, limit)
            .await?;
        let next_before = if page.has_more && after_seq.is_none() {
            page.messages.first().map(|message| message.id.clone())
        } else {
            None
        };
        Ok(ene_protocol::http::HistoryResponse {
            messages: page.messages.iter().map(chat_payload).collect(),
            next_before,
        })
    }

    /// Every companion as the settings and state frames show it.
    async fn companions(&self) -> ApiResult<Vec<CompanionState>> {
        Ok(self
            .kernel
            .list_companions()
            .await?
            .into_iter()
            .map(|companion| CompanionState {
                companion_id: companion.id,
                name: companion.profile.name,
                revision: companion.revision,
            })
            .collect())
    }

    /// Every paired node, connected or not, with its enabled switch.
    pub async fn nodes(&self) -> ApiResult<Vec<NodeState>> {
        let mut nodes = Vec::new();
        for client in self.auth.list_clients().await? {
            if !client.roles.contains(&ClientRole::Node) {
                continue;
            }
            let (enabled, revision) = self.auth.node_enabled(&client.client_id).await?;
            let connected = self.connections.is_node(&client.client_id);
            nodes.push(NodeState {
                client_id: client.client_id,
                label: client.label,
                enabled,
                connected,
                revision,
            });
        }
        Ok(nodes)
    }

    /// The full state a freshly connected presence receives: what the
    /// subscription fixed, plus every row read after it. The newest sequence of
    /// the log comes with it, so a `chat.message` frame already covered by this
    /// snapshot is not delivered twice.
    pub async fn snapshot(
        &self,
        subscription: &Subscription,
    ) -> ApiResult<(StateSnapshotPayload, u64)> {
        let page = self.store.list_history(None, None, None, 1).await?;
        // The page holds the newest message itself, so its own sequence is the
        // newest the snapshot covers.
        let newest_seq = page
            .messages
            .last()
            .map_or(0, |message| u64::try_from(message.seq).unwrap_or_default());
        let snapshot = StateSnapshotPayload {
            host_version: self.version.load(Ordering::Relaxed),
            latest_message_id: page.latest_message_id,
            history_epoch: subscription.history_epoch,
            companions: self.companions().await?,
            presences: subscription.presences.clone(),
            nodes: self.nodes().await?,
            active_turns: subscription.active_turns.clone(),
        };
        Ok((snapshot, newest_seq))
    }

    /// The saved settings a presence receives after a snapshot, without a
    /// secret in any of them.
    pub async fn settings(&self) -> ApiResult<StateSettingsPayload> {
        Ok(StateSettingsPayload {
            connections: self
                .store
                .list_records::<StoredConnection>(KIND_CONNECTION)
                .await?
                .into_iter()
                .map(|record| ConnectionRecordView {
                    connection_id: record.value.id,
                    display_name: record.value.label,
                    provider: ene_domain::id::PluginId::from(record.value.adapter),
                    settings: connection_settings(
                        record.value.settings,
                        record.value.secret_slot.is_some(),
                    ),
                    revision: record.revision,
                })
                .collect(),
            model_assignments: self
                .store
                .list_records::<StoredModelAssignment>(KIND_MODEL_ASSIGNMENT)
                .await?
                .into_iter()
                .map(|record| ModelAssignmentEntry {
                    slot: record.value.slot,
                    connection_id: record.value.connection_id,
                    model: record.value.model_id,
                    settings: record.value.settings.into_iter().collect(),
                    revision: record.revision,
                })
                .collect(),
            plugins: self.kernel.list_plugins().iter().map(plugin_view).collect(),
            last_checks: self
                .store
                .list_records::<ConnectionCheckView>(KIND_CONNECTION_CHECK)
                .await?
                .into_iter()
                .map(|record| record.value)
                .collect(),
        })
    }

    /// Keeps one connection check, replacing the one before it.
    pub async fn save_check(&self, check: &ConnectionCheckView) -> ApiResult<()> {
        let revision = self
            .store
            .get_record::<ConnectionCheckView>(KIND_CONNECTION_CHECK, check.connection_id.as_str())
            .await?
            .map_or(0, |record| record.revision);
        self.store
            .put_record(
                KIND_CONNECTION_CHECK,
                check.connection_id.as_str(),
                revision,
                check,
                &jiff::Timestamp::now().to_string(),
            )
            .await?;
        Ok(())
    }
}

/// One plugin as the settings frame names it, without its secrets. Only the
/// declaration says which settings are secret, so a plugin that did not load
/// this run shows none of them.
fn plugin_view(plugin: &PluginView) -> PluginSettingsView {
    PluginSettingsView {
        plugin_id: plugin.descriptor.id.clone(),
        enabled: plugin.enabled,
        settings: if plugin.loaded {
            redact_secrets(&plugin.descriptor.settings, &plugin.settings)
                .into_iter()
                .collect()
        } else {
            BTreeMap::new()
        },
        revision: plugin.revision,
    }
}

/// A connection's settings as a client may see them: a saved key shows as
/// `null`, and a connection without one has no `api_key` at all.
fn connection_settings(
    settings: serde_json::Map<String, serde_json::Value>,
    has_key: bool,
) -> BTreeMap<String, serde_json::Value> {
    let mut view: BTreeMap<_, _> = settings.into_iter().collect();
    view.remove("api_key");
    if has_key {
        view.insert("api_key".to_owned(), serde_json::Value::Null);
    }
    view
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(client_id: &str, session_id: &str) -> Connection {
        Connection {
            client_id: ClientId::from(client_id),
            roles: vec![ClientRole::Presence],
            session_id: session_id.to_owned(),
            closed: CancellationToken::new(),
        }
    }

    #[test]
    fn a_stale_session_closing_leaves_the_newer_one_intact() {
        let connections = Connections::default();
        let desk = ClientId::from("desk");
        let _replaced = connections.open(connection("desk", "sess_1"));
        let newer = connections.open(connection("desk", "sess_2"));

        assert!(
            !connections.close_session(&desk, "sess_1"),
            "the session that was replaced may not unregister the device"
        );
        assert!(!newer.is_cancelled(), "the newer session keeps its socket");

        assert!(connections.close_session(&desk, "sess_2"));
        assert!(newer.is_cancelled());
        assert!(
            !connections.close_session(&desk, "sess_2"),
            "a closed session is forgotten"
        );
    }
}
