#![forbid(unsafe_code)]

//! What the host remembers besides the kernel: who is connected on which
//! socket, the turns in flight, and the message ids a page can be asked about.
//!
//! The kernel owns the dialogue state. This module keeps the transport-level
//! view the HTTP and WebSocket layers share — the open Control WS sessions
//! (so a Voice WS can be tied to one and closed with it), the newest sequence
//! of every message the host broadcast (so `before` / `after` can be resolved
//! to a page), and a counter the settings screen uses as `host_version`.

use crate::auth::{AuthStore, HostGuard};
use crate::blobs::{AvatarStore, BlobStore};
use ene_domain::id::{ClientId, CompanionId, TurnId, UtteranceId};
use ene_domain::safety::Attachment;
use ene_domain::settings::redact_secrets;
use ene_domain::types::ClientRole;
use ene_host_kernel::{
    Kernel, KernelEvent, PluginView, TurnPhase, models::StoredConnection,
    models::StoredModelAssignment,
};
use ene_protocol::control::{
    ActiveTurnState, ChatMessagePayload, CompanionState, ConnectionCheckView, ConnectionRecordView,
    MessageInput, ModelAssignmentEntry, NodeState, PluginSettingsView, PresenceState,
    StateSettingsPayload, StateSnapshotPayload, TurnPhase as WireTurnPhase, UnreadNotice,
    WorkSessionSummary,
};
use ene_store::timeline::StoredMessage;
use parking_lot::RwLock;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::broadcast;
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
    /// The session id the client resumes with.
    pub session_id: String,
    /// Whether this presence declared audio output, so it may hold the floor.
    pub audio_output: bool,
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

    /// Every open session that holds the `presence` role, in device order.
    pub fn presences(&self) -> Vec<Connection> {
        self.open
            .read()
            .values()
            .filter(|connection| connection.roles.contains(&ClientRole::Presence))
            .cloned()
            .collect()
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

    /// The presence whose audio output holds the floor: the first audible one.
    pub fn voice_floor(&self) -> Option<ClientId> {
        self.presences()
            .into_iter()
            .find(|connection| connection.audio_output)
            .map(|connection| connection.client_id)
    }
}

/// One turn the host is streaming to its clients.
#[derive(Clone, Debug)]
pub struct TurnView {
    /// The companion answering.
    pub companion_id: CompanionId,
    /// Where the turn has got to.
    pub phase: TurnPhase,
    /// The text confirmed so far.
    pub buffered_text: String,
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
    /// Cancelled when the host stops serving, so every open socket closes with
    /// `1012` (`docs/api.md` 3-1, `CLOSE_SERVICE_RESTART`).
    pub shutdown: CancellationToken,
    version: AtomicU64,
    utterances: RwLock<Utterances>,
    turns: RwLock<BTreeMap<TurnId, TurnView>>,
    residency: RwLock<BTreeMap<CompanionId, ClientId>>,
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
            shutdown,
            version: AtomicU64::new(1),
            utterances: RwLock::new(Utterances::default()),
            turns: RwLock::new(BTreeMap::new()),
            residency: RwLock::new(BTreeMap::new()),
        }
    }

    /// The generation of the saved settings, sent as `host_version`.
    pub fn host_version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    /// Marks the saved settings as one generation newer.
    pub fn bump_host_version(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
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

    /// The presence one companion is currently on, if any.
    ///
    /// This mirror is what the `docs/api.md` 3-9 fan-out asks before it sends a
    /// `turn.delta` or a `turn.expression`: only the presence holding the
    /// companion draws a reply in progress.
    pub fn resident_of(&self, companion_id: &CompanionId) -> Option<ClientId> {
        self.residency.read().get(companion_id).cloned()
    }

    /// Records that a companion now lives on `client_id`.
    pub fn place_companion(&self, companion_id: &CompanionId, client_id: &ClientId) {
        self.residency
            .write()
            .insert(companion_id.clone(), client_id.clone());
    }

    /// Records that a companion lives nowhere any more.
    pub fn release_companion(&self, companion_id: &CompanionId) {
        self.residency.write().remove(companion_id);
    }

    /// The turn one companion is streaming right now.
    pub fn turn(&self, turn_id: &TurnId) -> Option<TurnView> {
        self.turns.read().get(turn_id).cloned()
    }

    /// Every turn in flight, in turn id order.
    pub fn active_turns(&self) -> Vec<ActiveTurnState> {
        self.turns
            .read()
            .iter()
            .map(|(turn_id, turn)| ActiveTurnState {
                companion_id: turn.companion_id.clone(),
                turn_id: turn_id.clone(),
                origin_utterance_id: None,
                phase: wire_phase(turn.phase),
                buffered_text: turn.buffered_text.clone(),
            })
            .collect()
    }

    /// Takes one kernel event into the transport view.
    pub fn absorb(&self, event: &KernelEvent) {
        match event {
            KernelEvent::TurnState {
                companion_id,
                turn_id,
                phase,
                ..
            } => {
                let mut turns = self.turns.write();
                match phase {
                    // A yielded turn stood aside for another companion: nothing
                    // of it is kept, so it is no longer in flight either.
                    TurnPhase::Completed
                    | TurnPhase::Stopped
                    | TurnPhase::Failed
                    | TurnPhase::Yielded => {
                        turns.remove(turn_id);
                    }
                    _ => {
                        let buffered = turns
                            .get(turn_id)
                            .map_or_else(String::new, |turn| turn.buffered_text.clone());
                        turns.insert(
                            turn_id.clone(),
                            TurnView {
                                companion_id: companion_id.clone(),
                                phase: *phase,
                                buffered_text: buffered,
                            },
                        );
                    }
                }
            }
            KernelEvent::TurnDelta { turn_id, text, .. } => {
                if let Some(turn) = self.turns.write().get_mut(turn_id) {
                    turn.buffered_text.push_str(text);
                }
            }
            KernelEvent::CompanionPlaced {
                companion_id,
                presence_client_id,
                ..
            } => self.place_companion(companion_id, presence_client_id),
            KernelEvent::CompanionDismissed { companion_id, .. } => {
                self.release_companion(companion_id);
            }
            KernelEvent::ClientDisconnected { client_id } => {
                self.residency
                    .write()
                    .retain(|_, holder| holder != client_id);
            }
            _ => {}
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
    ) -> crate::error::ApiResult<ene_protocol::http::HistoryResponse> {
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
    pub async fn companions(&self) -> Vec<CompanionState> {
        match self.kernel.list_companions().await {
            Ok(companions) => companions
                .into_iter()
                .map(|companion| CompanionState {
                    companion_id: companion.id,
                    name: companion.profile.name,
                    revision: companion.revision,
                })
                .collect(),
            Err(error) => {
                tracing::warn!(%error, "the companion list was not read");
                Vec::new()
            }
        }
    }

    /// Every connected presence, with the companions it currently holds.
    pub async fn presences(&self) -> Vec<PresenceState> {
        let stored = self.store.list_companions().await.unwrap_or_default();
        self.connections
            .presences()
            .into_iter()
            .map(|connection| {
                let active_companion_ids = stored
                    .iter()
                    .filter(|companion| {
                        !companion.dismissed
                            && companion.presence_client_id.as_ref() == Some(&connection.client_id)
                    })
                    .map(|companion| companion.id.clone())
                    .collect();
                PresenceState {
                    client_id: connection.client_id,
                    label: connection.label,
                    roles: connection.roles,
                    active_companion_ids,
                    connected: true,
                }
            })
            .collect()
    }

    /// Every paired node, connected or not, with its enabled switch.
    pub async fn nodes(&self) -> Vec<NodeState> {
        let clients = match self.auth.list_clients().await {
            Ok(clients) => clients,
            Err(error) => {
                tracing::warn!(%error, "the client list was not read");
                return Vec::new();
            }
        };
        let mut nodes = Vec::new();
        for client in clients {
            if !client.roles.contains(&ClientRole::Node) {
                continue;
            }
            let (enabled, revision) = self
                .auth
                .node_enabled(&client.client_id)
                .await
                .unwrap_or((true, 0));
            let open = self
                .connections
                .nodes()
                .into_iter()
                .find(|connection| connection.client_id == client.client_id);
            nodes.push(NodeState {
                client_id: client.client_id,
                label: client.label,
                summary: String::new(),
                enabled,
                connected: open.is_some(),
                revision,
            });
        }
        nodes
    }

    /// The running work sessions, oldest first.
    pub async fn work_sessions(&self) -> Vec<WorkSessionSummary> {
        let sessions = match self.store.list_work_sessions(None).await {
            Ok(sessions) => sessions,
            Err(error) => {
                tracing::warn!(%error, "the work sessions were not read");
                return Vec::new();
            }
        };
        let pending = self
            .store
            .list_pending_interactions()
            .await
            .unwrap_or_default();
        sessions
            .into_iter()
            .map(|session| WorkSessionSummary {
                title: session.goal.clone(),
                origin: session.origin,
                waiting_for_interaction: pending
                    .iter()
                    .any(|interaction| interaction.session_id.as_ref() == Some(&session.id)),
                session_id: session.id,
            })
            .collect()
    }

    /// The full state a freshly connected presence receives.
    pub async fn snapshot(&self) -> StateSnapshotPayload {
        let latest_message_id = self
            .store
            .list_history(None, None, None, 1)
            .await
            .ok()
            .and_then(|page| page.latest_message_id);
        StateSnapshotPayload {
            host_version: self.host_version(),
            latest_message_id,
            companions: self.companions().await,
            presences: self.presences().await,
            nodes: self.nodes().await,
            work_sessions: self.work_sessions().await,
            unread_notices: Vec::<UnreadNotice>::new(),
            interactions: Vec::new(),
            active_turns: self.active_turns(),
        }
    }

    /// The saved settings a presence receives after a snapshot.
    pub async fn settings(&self) -> StateSettingsPayload {
        StateSettingsPayload {
            connections: self.connection_views().await,
            model_assignments: self.assignment_views().await,
            plugins: self.plugin_views().await,
            last_checks: self.last_checks().await,
            presets: Vec::new(),
        }
    }

    async fn connection_views(&self) -> Vec<ConnectionRecordView> {
        let records = self
            .store
            .list_records::<StoredConnection>(ene_host_kernel::models::KIND_CONNECTION)
            .await
            .unwrap_or_default();
        records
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
            .collect()
    }

    async fn assignment_views(&self) -> Vec<ModelAssignmentEntry> {
        let records = self
            .store
            .list_records::<StoredModelAssignment>(ene_host_kernel::models::KIND_MODEL_ASSIGNMENT)
            .await
            .unwrap_or_default();
        records
            .into_iter()
            .map(|record| ModelAssignmentEntry {
                slot: record.value.slot,
                connection_id: record.value.connection_id,
                model: record.value.model_id,
                settings: record.value.settings.into_iter().collect(),
                revision: record.revision,
            })
            .collect()
    }

    async fn plugin_views(&self) -> Vec<PluginSettingsView> {
        let revisions: BTreeMap<String, u64> = self
            .store
            .list_records::<serde_json::Value>(ene_host_kernel::plugins::KIND_PLUGIN_STATE)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|record| (record.id, record.revision))
            .collect();
        self.kernel
            .list_plugins()
            .into_iter()
            .map(|plugin| plugin_view(&plugin, &revisions))
            .collect()
    }

    async fn last_checks(&self) -> Vec<ConnectionCheckView> {
        self.store
            .list_records::<ConnectionCheckView>(KIND_CONNECTION_CHECK)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|record| record.value)
            .collect()
    }

    /// Keeps one connection check, replacing the one before it.
    pub async fn save_check(&self, check: &ConnectionCheckView) {
        let revision = self
            .store
            .get_record::<ConnectionCheckView>(KIND_CONNECTION_CHECK, check.connection_id.as_str())
            .await
            .ok()
            .flatten()
            .map_or(0, |record| record.revision);
        let written = self
            .store
            .put_record(
                KIND_CONNECTION_CHECK,
                check.connection_id.as_str(),
                revision,
                check,
                &jiff::Timestamp::now().to_string(),
            )
            .await;
        if let Err(error) = written {
            tracing::warn!(%error, "the connection check was not saved");
        }
    }
}

/// One message as both the live stream and `/v1/history` name it.
pub fn chat_payload(message: &StoredMessage) -> ChatMessagePayload {
    ChatMessagePayload {
        id: message.id.clone(),
        seq: u64::try_from(message.seq).unwrap_or_default(),
        speaker_kind: message.speaker_kind,
        companion_id: message.companion_id.clone(),
        speaker_name: Some(message.speaker_name.clone()).filter(|name| !name.is_empty()),
        turn_id: message.turn_id.clone(),
        // The stored message keeps the full cause in its turn record; the
        // heading it shows above the text is not one of the columns here.
        cause: None,
        origin_utterance_id: message.origin_utterance_id.clone(),
        origin_client_id: message.origin_client_id.clone(),
        witness_companion_ids: message.witness_companion_ids.clone(),
        input: message.input.as_deref().and_then(message_input),
        text: message.text.clone(),
        attachments: attachments_of(&message.attachments_json),
        interrupted: message.interrupted,
        created_at: message.created_at.clone(),
    }
}

/// How the person's message reached the host, when the column says it.
fn message_input(input: &str) -> Option<MessageInput> {
    match input {
        "typed" => Some(MessageInput::Typed),
        "voice" => Some(MessageInput::Voice),
        _ => None,
    }
}

/// The attachments one stored row carries, or none when the column is not a
/// list this host understands.
fn attachments_of(attachments_json: &str) -> Vec<Attachment> {
    serde_json::from_str(attachments_json).unwrap_or_default()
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

/// The wire phase of a kernel phase.
fn wire_phase(phase: TurnPhase) -> WireTurnPhase {
    match phase {
        TurnPhase::QuickReply => WireTurnPhase::QuickReply,
        TurnPhase::Thinking => WireTurnPhase::Thinking,
        TurnPhase::Speaking => WireTurnPhase::Speaking,
        TurnPhase::Completed => WireTurnPhase::Completed,
        TurnPhase::Stopped => WireTurnPhase::Stopped,
        TurnPhase::Failed => WireTurnPhase::Failed,
        TurnPhase::Yielded => WireTurnPhase::Yielded,
    }
}

/// Keeps the transport view up to date from the kernel's broadcast, so an
/// HTTP page can resolve a message id and a snapshot can draw a live turn.
pub fn spawn_event_mirror(state: Arc<HostState>) {
    let mut events = state.kernel.subscribe_events();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(sequenced) => state.absorb(&sequenced.event),
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "the transport view missed some events");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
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
            audio_output: true,
            closed: CancellationToken::new(),
        });
        assert_eq!(connections.voice_floor(), Some(ClientId::from("desk")));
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
        assert!(connections.presences().is_empty());
        assert_eq!(connections.voice_floor(), None);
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
            audio_output: true,
            closed: CancellationToken::new(),
        });
        let newer = connections.open(Connection {
            client_id: desk.clone(),
            label: "Desk".to_owned(),
            roles: vec![ClientRole::Presence],
            session_id: "sess_2".to_owned(),
            audio_output: true,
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
