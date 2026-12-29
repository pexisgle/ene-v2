#![forbid(unsafe_code)]

//! What the host remembers besides the kernel: who is connected on which
//! socket, and the message ids a page can be asked about.
//!
//! The kernel owns the dialogue state. This module keeps the transport-level
//! view the HTTP and WebSocket layers share — the open Control WS sessions (so a
//! Voice WS can be tied to one and closed with it), the newest sequence of every
//! message the host broadcast (so `before` / `after` can be resolved to a page),
//! and a counter the settings screen uses as `host_version`.

use crate::auth::{AuthStore, HostGuard};
use crate::blobs::{AvatarStore, BlobStore};
use crate::error::ApiResult;
use ene_domain::id::{ClientId, CompanionId, UtteranceId};
use ene_domain::settings::redact_secrets;
use ene_domain::types::ClientRole;
use ene_host_kernel::{
    Kernel, PluginView, Subscription, chat_payload, models::StoredConnection,
    models::StoredModelAssignment,
};
use ene_protocol::control::{
    CompanionState, ConnectionCheckView, ConnectionRecordView, ModelAssignmentEntry, NodeState,
    PluginSettingsView, ServerControlMessage, StateSettingsPayload, StateSnapshotPayload,
    UnreadNotice, WorkSessionSummary,
};
use parking_lot::RwLock;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio_util::sync::CancellationToken;

/// The `records` kind one connection check is kept under.
pub const KIND_CONNECTION_CHECK: &str = "connection_check";

/// How many sockets may sit in the `hello` handshake at once.
pub const MAX_PENDING_HANDSHAKES: usize = 32;

/// How many utterances the host remembers, so `POST /v1/utterances/{id}/stop`
/// can still find the message that started an old one without growing forever.
pub const MAX_REMEMBERED_UTTERANCES: usize = 1_024;

/// One open Control WS session.
#[derive(Clone, Debug)]
pub struct Connection {
    /// The device the token is bound to.
    pub client_id: ClientId,
    /// The display name the client declared.
    pub label: String,
    /// The roles the token granted.
    pub roles: Vec<ClientRole>,
    /// The session id this connection was given, which a Voice WS names.
    pub session_id: String,
    /// Cancelled when the Control WS ends, which closes its Voice WS too.
    pub closed: CancellationToken,
}

/// The Control WS sessions this host currently holds.
#[derive(Clone, Debug, Default)]
pub struct Connections {
    open: Arc<RwLock<BTreeMap<ClientId, Connection>>>,
}

impl Connections {
    /// Registers (or replaces) one session and answers the token its Voice WS
    /// watches.
    ///
    /// A device that reconnects replaces its previous session: that session's
    /// token is cancelled here, so its Control WS closes with `4004`
    /// (`docs/api.md` 3-1, `CLOSE_REPLACED`) and its Voice WS follows.
    pub fn open(&self, connection: Connection) -> CancellationToken {
        let closed = connection.closed.clone();
        let mut open = self.open.write();
        if let Some(previous) = open.get(&connection.client_id) {
            previous.closed.cancel();
        }
        open.insert(connection.client_id.clone(), connection);
        closed
    }

    /// Replaces the declaration of a session that is already open.
    pub fn update(&self, client_id: &ClientId, changed: impl FnOnce(&mut Connection)) {
        if let Some(connection) = self.open.write().get_mut(client_id) {
            changed(connection);
        }
    }

    /// Forgets one session.
    pub fn close(&self, client_id: &ClientId) {
        if let Some(connection) = self.open.write().remove(client_id) {
            connection.closed.cancel();
        }
    }

    /// Forgets one session only while it is still the one `session_id` names.
    ///
    /// A session that closes after a newer connection of the same device took
    /// its place must neither remove nor cancel that newer one, so the caller is
    /// told whether it is still the current holder.
    pub fn close_session(&self, client_id: &ClientId, session_id: &str) -> bool {
        let mut open = self.open.write();
        let current = open
            .get(client_id)
            .is_some_and(|connection| connection.session_id == session_id);
        if !current {
            return false;
        }
        if let Some(connection) = open.remove(client_id) {
            connection.closed.cancel();
        }
        true
    }

    /// Whether one session still holds the `node` role.
    pub fn is_node(&self, client_id: &ClientId) -> bool {
        self.get(client_id)
            .is_some_and(|connection| connection.roles.contains(&ClientRole::Node))
    }

    /// Every open session that holds the `node` role, in device order.
    pub fn nodes(&self) -> Vec<Connection> {
        self.open
            .read()
            .values()
            .filter(|connection| connection.roles.contains(&ClientRole::Node))
            .cloned()
            .collect()
    }

    /// One open session.
    pub fn get(&self, client_id: &ClientId) -> Option<Connection> {
        self.open.read().get(client_id).cloned()
    }

    /// The open session a Voice WS names, when both the device and its session
    /// id match.
    pub fn linked(&self, client_id: &ClientId, session_id: &str) -> Option<Connection> {
        self.get(client_id)
            .filter(|connection| connection.session_id == session_id)
    }
}

/// The bounded memory of which client message started which utterance.
///
/// A long-running host would otherwise keep one entry per sentence ever sent,
/// so the oldest goes as the newest arrives.
#[derive(Debug, Default)]
struct Utterances {
    by_id: BTreeMap<UtteranceId, String>,
    order: VecDeque<UtteranceId>,
}

impl Utterances {
    /// The client message id one utterance came from, while it is remembered.
    fn get(&self, utterance_id: &UtteranceId) -> Option<String> {
        self.by_id.get(utterance_id).cloned()
    }

    /// Remembers one utterance, forgetting the oldest once the map is full.
    fn insert(&mut self, utterance_id: UtteranceId, client_message_id: String) {
        if self
            .by_id
            .insert(utterance_id.clone(), client_message_id)
            .is_none()
        {
            self.order.push_back(utterance_id);
        }
        while self.order.len() > MAX_REMEMBERED_UTTERANCES {
            if let Some(oldest) = self.order.pop_front() {
                self.by_id.remove(&oldest);
            }
        }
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
    /// The running work sessions.
    WorkSessions,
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
    /// Short-lived binaries.
    pub blobs: BlobStore,
    /// Content-addressed avatars.
    pub avatars: AvatarStore,
    /// The `Host` / `Origin` / CORS rules.
    pub guard: HostGuard,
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
    version: AtomicU64,
    utterances: RwLock<Utterances>,
    /// Held while one area is announced, so an older frame never follows a
    /// newer one.
    announcing: tokio::sync::Mutex<()>,
}

impl HostState {
    /// The state over one wired kernel.
    pub fn new(
        kernel: Kernel,
        store: ene_store::CoreStore,
        state_dir: &std::path::Path,
        runtime_dir: &std::path::Path,
        guard: HostGuard,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            auth: AuthStore::with_token_dir(store.clone(), runtime_dir),
            blobs: BlobStore::new(),
            avatars: AvatarStore::new(state_dir),
            kernel,
            store,
            guard,
            connections: Connections::default(),
            handshakes: Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_HANDSHAKES)),
            sessions: tokio::sync::Mutex::new(()),
            shutdown,
            version: AtomicU64::new(1),
            utterances: RwLock::new(Utterances::default()),
            announcing: tokio::sync::Mutex::new(()),
        }
    }

    /// The generation of the saved settings, sent as `host_version`.
    pub fn host_version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    /// Remembers which turn one client message started, so
    /// `POST /v1/utterances/{id}/stop` can find it.
    pub fn remember_utterance(&self, utterance_id: &UtteranceId, client_message_id: &str) {
        self.utterances
            .write()
            .insert(utterance_id.clone(), client_message_id.to_owned());
    }

    /// The client message id one utterance came from, while it is remembered.
    pub fn client_message_of(&self, utterance_id: &UtteranceId) -> Option<String> {
        self.utterances.read().get(utterance_id)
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
            Area::WorkSessions => self
                .work_sessions()
                .await
                .map(|work_sessions| ServerControlMessage::StateWorkSessions { work_sessions }),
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
    pub async fn companions(&self) -> ApiResult<Vec<CompanionState>> {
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
                summary: String::new(),
                enabled,
                connected,
                revision,
            });
        }
        Ok(nodes)
    }

    /// The running work sessions, oldest first.
    pub async fn work_sessions(&self) -> ApiResult<Vec<WorkSessionSummary>> {
        let pending = self.store.list_pending_interactions().await?;
        Ok(self
            .store
            .list_work_sessions(None)
            .await?
            .into_iter()
            .map(|session| WorkSessionSummary {
                title: session.goal.clone(),
                origin: session.origin,
                waiting_for_interaction: pending
                    .iter()
                    .any(|interaction| interaction.session_id.as_ref() == Some(&session.id)),
                session_id: session.id,
            })
            .collect())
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
        let latest_message_id = page.latest_message_id.clone();
        let newest_seq = match &latest_message_id {
            Some(message_id) => {
                let seq = self
                    .store
                    .message_seq(message_id)
                    .await?
                    .unwrap_or_default();
                u64::try_from(seq).unwrap_or_default()
            }
            None => 0,
        };
        let snapshot = StateSnapshotPayload {
            host_version: self.host_version(),
            latest_message_id,
            history_epoch: subscription.history_epoch,
            companions: self.companions().await?,
            presences: subscription.presences.clone(),
            voice_floor_client_id: subscription.voice_floor_client_id.clone(),
            nodes: self.nodes().await?,
            work_sessions: self.work_sessions().await?,
            unread_notices: Vec::<UnreadNotice>::new(),
            interactions: Vec::new(),
            active_turns: subscription.active_turns.clone(),
        };
        Ok((snapshot, newest_seq))
    }

    /// The saved settings a presence receives after a snapshot.
    pub async fn settings(&self) -> ApiResult<StateSettingsPayload> {
        Ok(StateSettingsPayload {
            connections: self.connection_views().await?,
            model_assignments: self.assignment_views().await?,
            plugins: self.plugin_views().await?,
            last_checks: self.last_checks().await?,
            presets: Vec::new(),
        })
    }

    async fn connection_views(&self) -> ApiResult<Vec<ConnectionRecordView>> {
        Ok(self
            .store
            .list_records::<StoredConnection>(ene_host_kernel::models::KIND_CONNECTION)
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
            .collect())
    }

    async fn assignment_views(&self) -> ApiResult<Vec<ModelAssignmentEntry>> {
        Ok(self
            .store
            .list_records::<StoredModelAssignment>(ene_host_kernel::models::KIND_MODEL_ASSIGNMENT)
            .await?
            .into_iter()
            .map(|record| ModelAssignmentEntry {
                slot: record.value.slot,
                connection_id: record.value.connection_id,
                model: record.value.model_id,
                settings: record.value.settings.into_iter().collect(),
                revision: record.revision,
            })
            .collect())
    }

    async fn plugin_views(&self) -> ApiResult<Vec<PluginSettingsView>> {
        let revisions: BTreeMap<String, u64> = self
            .store
            .list_records::<serde_json::Value>(ene_host_kernel::plugins::KIND_PLUGIN_STATE)
            .await?
            .into_iter()
            .map(|record| (record.id, record.revision))
            .collect();
        Ok(self
            .kernel
            .list_plugins()
            .into_iter()
            .map(|plugin| plugin_view(&plugin, &revisions))
            .collect())
    }

    async fn last_checks(&self) -> ApiResult<Vec<ConnectionCheckView>> {
        Ok(self
            .store
            .list_records::<ConnectionCheckView>(KIND_CONNECTION_CHECK)
            .await?
            .into_iter()
            .map(|record| record.value)
            .collect())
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
fn plugin_view(plugin: &PluginView, revisions: &BTreeMap<String, u64>) -> PluginSettingsView {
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
        revision: revisions
            .get(plugin.descriptor.id.as_str())
            .copied()
            .unwrap_or(0),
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

    #[test]
    fn the_redaction_never_returns_a_secret() {
        let mut settings = serde_json::Map::new();
        settings.insert("api_key".to_owned(), serde_json::json!("sk-secret"));
        settings.insert("endpoint".to_owned(), serde_json::json!("http://x"));
        let view = connection_settings(settings.clone(), true);
        assert_eq!(view.get("api_key"), Some(&serde_json::Value::Null));
        assert_eq!(
            connection_settings(settings, false).get("api_key"),
            None,
            "a connection without a key names none at all"
        );
        assert_eq!(view.get("endpoint"), Some(&serde_json::json!("http://x")));
    }

    #[test]
    fn a_connection_that_disconnects_closes_its_watchers() {
        let connections = Connections::default();
        let closed = connections.open(Connection {
            client_id: ClientId::from("desk"),
            label: "Desk".to_owned(),
            roles: vec![ClientRole::Presence],
            session_id: "sess_1".to_owned(),
            closed: CancellationToken::new(),
        });
        assert!(
            connections
                .linked(&ClientId::from("desk"), "sess_1")
                .is_some()
        );
        assert!(
            connections
                .linked(&ClientId::from("desk"), "sess_2")
                .is_none()
        );
        connections.close(&ClientId::from("desk"));
        assert!(closed.is_cancelled());
        assert!(connections.nodes().is_empty());
    }

    #[test]
    fn a_stale_session_closing_leaves_the_newer_one_intact() {
        let connections = Connections::default();
        let desk = ClientId::from("desk");
        let _replaced = connections.open(Connection {
            client_id: desk.clone(),
            label: "Desk".to_owned(),
            roles: vec![ClientRole::Presence],
            session_id: "sess_1".to_owned(),
            closed: CancellationToken::new(),
        });
        let newer = connections.open(Connection {
            client_id: desk.clone(),
            label: "Desk".to_owned(),
            roles: vec![ClientRole::Presence],
            session_id: "sess_2".to_owned(),
            closed: CancellationToken::new(),
        });

        assert!(
            !connections.close_session(&desk, "sess_1"),
            "the session that was replaced may not unregister the device"
        );
        assert!(!newer.is_cancelled(), "the newer session keeps its socket");
        assert!(connections.linked(&desk, "sess_2").is_some());

        assert!(connections.close_session(&desk, "sess_2"));
        assert!(newer.is_cancelled());
        assert!(connections.get(&desk).is_none());
    }

    #[test]
    fn the_remembered_utterances_stay_bounded() {
        let mut utterances = Utterances::default();
        let first = UtteranceId::new_uuid();
        utterances.insert(first.clone(), "client_msg_0".to_owned());
        for index in 1..=MAX_REMEMBERED_UTTERANCES + 8 {
            utterances.insert(UtteranceId::new_uuid(), format!("client_msg_{index}"));
        }
        assert_eq!(
            utterances.by_id.len(),
            MAX_REMEMBERED_UTTERANCES,
            "the memory stops growing"
        );
        assert_eq!(
            utterances.by_id.len(),
            utterances.order.len(),
            "the order and the map never drift apart"
        );
        assert!(
            utterances.get(&first).is_none(),
            "the oldest utterance is forgotten first"
        );
    }
}
