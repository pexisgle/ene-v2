#![forbid(unsafe_code)]

//! The two WebSockets: Control WS (`/v1/ws/control`) and Voice WS
//! (`/v1/ws/voice`), per `docs/api.md` sections 3 and 4.
//!
//! Both sockets authenticate the same way: the `Authorization: Bearer` header
//! of the upgrade, or `hello.auth.token` inside three seconds. A Control WS
//! then declares its roles, receives `welcome` (resumed or snapshot) and from
//! then on carries JSON only — a binary frame is a protocol violation. A Voice
//! WS is tied to one Control WS session id and closes when that session does.

use crate::auth::AuthPrincipal;
use crate::state::{Connection, HostState, chat_payload};
use axum::{
    extract::{
        State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code},
    },
    http::HeaderMap,
    response::Response,
};
use ene_domain::id::ClientId;
use ene_domain::safety::Stimulus;
use ene_domain::types::{ClientRole, ErrorReason};
use ene_host_kernel::{
    ClientHello, DeltaPhase, EventResume, KernelEvent, NodeDeclaration, PresenceDeclaration,
    SequencedEvent, TurnFailure, TurnPhase,
};
use ene_protocol::control::{
    ClientControlMessage, ErrorPayload, HelloPayload, NodeCaps, PresenceCaps, ServerControlMessage,
    TurnDeltaPayload, TurnExpressionPayload, TurnFailure as WireFailure, TurnPhase as WirePhase,
    TurnStatePayload, TurnStreamPhase, WelcomeMode, WelcomePayload,
};
use ene_protocol::envelope::{RawEnvelope, SUPPORTED_VERSIONS};
use ene_protocol::voice::{
    ClientVoiceMessage, ServerVoiceMessage, VoiceBinaryHeader, VoiceWelcomePayload,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// How long a client has to send its `hello` after the upgrade.
const HELLO_TIMEOUT: Duration = Duration::from_secs(3);
/// How often the host pings a client.
const PING_INTERVAL: Duration = Duration::from_secs(10);
/// How long a silent connection lives before it counts as gone.
const LIVENESS_TIMEOUT: Duration = Duration::from_secs(25);

/// The close code a refused token closes with (`docs/api.md` 2-2).
const CLOSE_UNAUTHORIZED: u16 = 4001;
/// The close code a device claiming another's id or role closes with.
const CLOSE_FORBIDDEN: u16 = 4003;
/// The close code a connection that sent no `hello` in time closes with.
const CLOSE_TIMEOUT: u16 = 4008;

/// `GET /v1/ws/control`: the Control WS.
pub async fn control(
    State(state): State<Arc<HostState>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let bearer = crate::http::bearer_token(&headers);
    upgrade.on_upgrade(move |socket| async move {
        serve_control(state, socket, bearer).await;
    })
}

/// `GET /v1/ws/voice`: the Voice WS of one presence.
pub async fn voice(
    State(state): State<Arc<HostState>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let bearer = crate::http::bearer_token(&headers);
    upgrade.on_upgrade(move |socket| async move {
        serve_voice(state, socket, bearer).await;
    })
}

/// Why a connection was refused before it became a session.
#[derive(Debug)]
struct Refusal {
    /// The WebSocket close code this refusal closes with.
    code: u16,
    /// The typed reason the `error` frame carries.
    reason: ErrorReason,
    /// One sentence for the log and the developer.
    message: String,
}

impl Refusal {
    fn of(code: u16, reason: ErrorReason, message: impl Into<String>) -> Self {
        Self {
            code,
            reason,
            message: message.into(),
        }
    }
}

/// Everything a checked `hello` declared.
struct Declaration {
    principal: AuthPrincipal,
    session_id: String,
    last_seq: Option<u64>,
    label: String,
    watch_kinds: Vec<String>,
    roles: Vec<ClientRole>,
    presence: Option<PresenceCaps>,
    node: Option<NodeCaps>,
}

/// One accepted Control WS connection.
struct Session {
    state: Arc<HostState>,
    socket: WebSocket,
    principal: AuthPrincipal,
    session_id: String,
    /// The newest sequence the client had when it reconnected, if any.
    last_seq: Option<u64>,
    label: String,
    watch_kinds: Vec<String>,
    roles: Vec<ClientRole>,
    presence: Option<PresenceCaps>,
    node: Option<NodeCaps>,
    events: broadcast::Receiver<SequencedEvent>,
}

/// Reads the `hello`, authenticates the device, answers `welcome` and syncs.
async fn serve_control(state: Arc<HostState>, mut socket: WebSocket, bearer: Option<String>) {
    let declaration = match read_hello(&mut socket, &state, bearer.as_deref()).await {
        Ok(declaration) => declaration,
        Err(refusal) => {
            refuse_control(socket, refusal).await;
            return;
        }
    };
    let mut session = Session {
        events: state.kernel.subscribe_events(),
        state: state.clone(),
        socket,
        principal: declaration.principal,
        session_id: declaration.session_id,
        last_seq: declaration.last_seq,
        label: declaration.label,
        watch_kinds: declaration.watch_kinds,
        roles: declaration.roles,
        presence: declaration.presence,
        node: declaration.node,
    };
    if let Err(refusal) = session.start().await {
        refuse_control(session.socket, refusal).await;
        return;
    }
    session.run().await;
    session.depart().await;
}

/// Logs one refusal and closes the socket with the typed `error` frame.
async fn refuse_control(socket: WebSocket, refusal: Refusal) {
    tracing::info!(
        reason = ?refusal.reason,
        message = %refusal.message,
        "a control connection was refused"
    );
    refuse(socket, refusal).await;
}

/// Reads and checks the first frame of a Control WS connection.
async fn read_hello(
    socket: &mut WebSocket,
    state: &Arc<HostState>,
    bearer: Option<&str>,
) -> Result<Declaration, Refusal> {
    let envelope = next_envelope(socket, HELLO_TIMEOUT).await?;
    envelope.check_version().map_err(|error| {
        Refusal::of(
            CLOSE_UNAUTHORIZED,
            ErrorReason::UnsupportedVersion,
            error.to_string(),
        )
    })?;
    let message = ClientControlMessage::from_envelope(envelope).map_err(|error| {
        Refusal::of(
            CLOSE_UNAUTHORIZED,
            ErrorReason::InvalidInput,
            error.to_string(),
        )
    })?;
    let hello: HelloPayload = match message {
        ClientControlMessage::Hello(hello) => hello,
        _ => {
            return Err(Refusal::of(
                CLOSE_UNAUTHORIZED,
                ErrorReason::InvalidInput,
                "the first frame must be `hello`",
            ));
        }
    };
    let token = bearer_of(&hello, bearer)?;
    let principal = state
        .auth
        .authenticate_bearer(&token)
        .await
        .ok_or_else(|| {
            Refusal::of(
                CLOSE_UNAUTHORIZED,
                ErrorReason::Unauthorized,
                "that token is not valid for this host",
            )
        })?;
    if principal.client_id != hello.client_id {
        return Err(Refusal::of(
            CLOSE_FORBIDDEN,
            ErrorReason::Forbidden,
            format!(
                "the token is bound to {}, not {}",
                principal.client_id, hello.client_id
            ),
        ));
    }
    let roles = declared_roles(&hello, &principal)?;
    Ok(Declaration {
        principal,
        session_id: hello.session_id.unwrap_or_default(),
        last_seq: hello.last_seq,
        label: hello.label,
        watch_kinds: hello.watch_kinds,
        roles,
        presence: hello.presence,
        node: hello.node,
    })
}

/// The token a `hello` carries, from its `auth` or the upgrade header.
fn bearer_of(hello: &HelloPayload, bearer: Option<&str>) -> Result<String, Refusal> {
    hello
        .auth
        .as_ref()
        .map(|auth| auth.token.clone())
        .or_else(|| bearer.map(str::to_owned))
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            Refusal::of(
                CLOSE_UNAUTHORIZED,
                ErrorReason::Unauthorized,
                "no bearer token was offered",
            )
        })
}

/// The roles one `hello` declares, checked against the token.
fn declared_roles(
    hello: &HelloPayload,
    principal: &AuthPrincipal,
) -> Result<Vec<ClientRole>, Refusal> {
    let mut roles = Vec::new();
    if hello.presence.is_some() {
        roles.push(ClientRole::Presence);
    }
    if hello.node.is_some() {
        roles.push(ClientRole::Node);
    }
    if roles.is_empty() {
        return Err(Refusal::of(
            CLOSE_FORBIDDEN,
            ErrorReason::Forbidden,
            "a connection must declare the `presence` or `node` role",
        ));
    }
    if let Some(extra) = roles.iter().find(|role| !principal.roles.contains(role)) {
        return Err(Refusal::of(
            CLOSE_FORBIDDEN,
            ErrorReason::Forbidden,
            format!("the token does not grant the {extra:?} role"),
        ));
    }
    Ok(roles)
}

impl Session {
    /// Answers `welcome` and the first synchronisation frames.
    async fn start(&mut self) -> Result<(), Refusal> {
        let resume = self.resume();
        let mode = self.welcome_mode(&resume);
        // The declaration is registered before `welcome` goes out, so a client
        // that acts on `welcome` never races the kernel's own writes.
        self.join_kernel().await?;
        self.send(&ServerControlMessage::Welcome(WelcomePayload {
            session_id: self.session_id.clone(),
            mode,
            supported_versions: SUPPORTED_VERSIONS.to_vec(),
        }))
        .await;
        self.publish_resume(resume).await;
        Ok(())
    }

    /// How this connection resumes: the events it missed, or a snapshot.
    fn resume(&mut self) -> EventResume {
        match (&self.session_id, self.last_seq) {
            (session_id, Some(last_seq)) if !session_id.is_empty() => self
                .state
                .kernel
                .resume_or_snapshot(&session_id.clone(), last_seq),
            _ => self.state.kernel.resume_or_snapshot("", 0),
        }
    }

    /// The mode `welcome` announces, taking the host's session id on a snapshot.
    fn welcome_mode(&mut self, resume: &EventResume) -> WelcomeMode {
        match resume {
            EventResume::Resumed(_) => WelcomeMode::Resumed,
            EventResume::Snapshot { session_id } => {
                self.session_id.clone_from(session_id);
                WelcomeMode::Snapshot
            }
        }
    }

    /// Registers the declaration with the kernel and this process's registry.
    async fn join_kernel(&mut self) -> Result<(), Refusal> {
        self.state
            .kernel
            .connect_client(self.hello())
            .await
            .map_err(|error| Refusal::of(CLOSE_FORBIDDEN, error.reason, error.message))?;
        self.state.connections.open(Connection {
            client_id: self.principal.client_id.clone(),
            label: self.label.clone(),
            roles: self.roles.clone(),
            session_id: self.session_id.clone(),
            audio_output: self
                .presence
                .as_ref()
                .is_some_and(|presence| presence.audio.output),
            closed: CancellationToken::new(),
        });
        Ok(())
    }

    /// Replays the missed events, or sends the full state instead.
    async fn publish_resume(&mut self, resume: EventResume) {
        match resume {
            EventResume::Resumed(events) => {
                for event in events {
                    self.forward(&event).await;
                }
            }
            EventResume::Snapshot { .. } => self.send_snapshot().await,
        }
    }

    /// Lets the kernel and the registry know this device is gone.
    async fn depart(&mut self) {
        self.state.connections.close(&self.principal.client_id);
        if let Err(error) = self
            .state
            .kernel
            .disconnect_client(&self.principal.client_id)
            .await
        {
            tracing::debug!(%error, "the client was already gone from the kernel");
        }
    }
    /// Sends the full state a snapshot resume needs, and never the settings of
    /// a node-only connection (`docs/api.md` 3-2, least privilege).
    async fn send_snapshot(&mut self) {
        if !self.is_presence() {
            self.send(&ServerControlMessage::StateGuard {
                interaction_pending: false,
            })
            .await;
            return;
        }
        let snapshot = self.state.snapshot().await;
        self.send(&ServerControlMessage::StateSnapshot(Box::new(snapshot)))
            .await;
        let settings = self.state.settings().await;
        self.send(&ServerControlMessage::StateSettings(Box::new(settings)))
            .await;
    }

    /// The declaration this session currently holds, as the kernel wants it.
    fn hello(&self) -> ClientHello {
        ClientHello {
            client_id: self.principal.client_id.clone(),
            session_id: self.session_id.clone(),
            label: self.label.clone(),
            roles: self.roles.clone(),
            presence: self.presence.as_ref().map(presence_declaration),
            node: self.node.as_ref().map(|node| NodeDeclaration {
                label: self.label.clone(),
                enabled: true,
                summary: node.summary.clone(),
                tools: node.tools.clone(),
                watch_kinds: self.watch_kinds.clone(),
            }),
        }
    }

    fn is_presence(&self) -> bool {
        self.roles.contains(&ClientRole::Presence)
    }

    /// The main loop: client frames, kernel events and the keepalive.
    async fn run(&mut self) {
        let mut ticker = tokio::time::interval(PING_INTERVAL);
        let mut last_seen = tokio::time::Instant::now();
        loop {
            let step = tokio::select! {
                incoming = self.socket.recv() => {
                    last_seen = tokio::time::Instant::now();
                    self.client_step(incoming).await
                }
                event = self.events.recv() => self.event_step(event).await,
                _ = ticker.tick() => self.keepalive_step(last_seen).await,
            };
            if !step.keep_going() {
                return;
            }
        }
    }

    /// One incoming client frame.
    async fn client_step(&mut self, incoming: Option<Result<Message, axum::Error>>) -> Step {
        match incoming {
            Some(Ok(message)) => Step::of(self.on_frame(message).await),
            _ => Step::Stop,
        }
    }

    /// One broadcast kernel event.
    async fn event_step(
        &mut self,
        event: Result<SequencedEvent, broadcast::error::RecvError>,
    ) -> Step {
        match event {
            Ok(sequenced) => {
                self.forward(&sequenced).await;
                Step::Continue
            }
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!(missed, client = %self.principal.client_id, "a client missed events; sending a snapshot");
                self.send_snapshot().await;
                Step::Continue
            }
            Err(broadcast::error::RecvError::Closed) => Step::Stop,
        }
    }

    /// The keepalive: ping, and give up on a client that stopped answering.
    async fn keepalive_step(&mut self, last_seen: tokio::time::Instant) -> Step {
        if last_seen.elapsed() > LIVENESS_TIMEOUT {
            tracing::info!(client = %self.principal.client_id, "a silent connection was closed");
            return Step::Stop;
        }
        Step::of(self.send(&ServerControlMessage::Ping).await)
    }

    /// Handles one client frame; `false` ends the connection.
    async fn on_frame(&mut self, message: Message) -> bool {
        let text = match message {
            Message::Text(text) => text,
            Message::Binary(_) => {
                self.close_with(
                    close_code::UNSUPPORTED,
                    "the control socket carries JSON only",
                )
                .await;
                return false;
            }
            Message::Ping(_) | Message::Pong(_) => return true,
            Message::Close(_) => return false,
        };
        let envelope: RawEnvelope = match serde_json::from_str(text.as_str()) {
            Ok(envelope) => envelope,
            Err(error) => {
                return self
                    .send_error(ErrorReason::InvalidInput, error.to_string())
                    .await;
            }
        };
        if let Err(error) = envelope.check_version() {
            self.send(&ServerControlMessage::Error(ErrorPayload {
                reason: ErrorReason::UnsupportedVersion,
                message: error.to_string(),
                field: None,
                supported_versions: Some(SUPPORTED_VERSIONS.to_vec()),
            }))
            .await;
            self.close_with(close_code::PROTOCOL, "unsupported protocol version")
                .await;
            return false;
        }
        let id = envelope.id.clone();
        match ClientControlMessage::from_envelope(envelope) {
            Ok(message) => self.dispatch(message, id).await,
            Err(error) => {
                self.send_error(ErrorReason::InvalidInput, error.to_string())
                    .await
            }
        }
    }

    /// Applies one client message; `false` ends the connection.
    async fn dispatch(&mut self, message: ClientControlMessage, id: Option<String>) -> bool {
        match message {
            ClientControlMessage::ClientUpdate(update) => self.on_update(update).await,
            ClientControlMessage::CompanionCall(target) => {
                let client_id = self.principal.client_id.clone();
                match self
                    .state
                    .kernel
                    .call_companion(&client_id, &target.companion_id)
                    .await
                {
                    Ok(_) => true,
                    Err(error) => self.send_error(error.reason, error.message).await,
                }
            }
            ClientControlMessage::CompanionDismiss(target) => {
                let client_id = self.principal.client_id.clone();
                match self
                    .state
                    .kernel
                    .dismiss_companion(&client_id, &target.companion_id)
                    .await
                {
                    Ok(_) => true,
                    Err(error) => self.send_error(error.reason, error.message).await,
                }
            }
            ClientControlMessage::StimulusEmit(stimulus) => self.on_stimulus(stimulus, id).await,
            ClientControlMessage::InteractionAnswer { .. }
            | ClientControlMessage::InteractionDefer { .. } => {
                self.send_error(
                    ErrorReason::NotFound,
                    "no confirmation is waiting on this host",
                )
                .await
            }
            ClientControlMessage::NodeResult { .. } => true,
            ClientControlMessage::Ping => self.send(&ServerControlMessage::Pong).await,
            ClientControlMessage::Pong => true,
            ClientControlMessage::Hello(_) => {
                self.send_error(ErrorReason::InvalidInput, "`hello` may only be sent once")
                    .await
            }
        }
    }

    /// Re-declares what this device holds without moving a companion.
    async fn on_update(&mut self, update: ene_protocol::control::ClientUpdatePayload) -> bool {
        if let Some(label) = update.label {
            self.label = label;
        }
        if let Some(watch_kinds) = update.watch_kinds {
            self.watch_kinds = watch_kinds;
        }
        if let Some(presence) = update.presence {
            self.presence = Some(presence);
        }
        if let Some(node) = update.node {
            self.node = Some(node);
        }
        let hello = self.hello();
        let client_id = hello.client_id.clone();
        if let Err(error) = self.state.kernel.update_client(hello).await {
            return self.send_error(error.reason, error.message).await;
        }
        let label = self.label.clone();
        let roles = self.roles.clone();
        let audio_output = self
            .presence
            .as_ref()
            .is_some_and(|presence| presence.audio.output);
        self.state.connections.update(&client_id, |connection| {
            connection.label = label;
            connection.roles = roles;
            connection.audio_output = audio_output;
        });
        true
    }

    /// Accepts one stimulus, answering `stimulus.accepted` with its own id.
    async fn on_stimulus(
        &mut self,
        stimulus: ene_protocol::control::StimulusEmitPayload,
        id: Option<String>,
    ) -> bool {
        let kind = stimulus.kind;
        let client_message_id = id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let request = Stimulus {
            id: client_message_id.clone(),
            kind,
            urgency: stimulus.urgency,
            source_client_id: Some(self.principal.client_id.clone()),
            target_companion_id: stimulus.target_companion_id,
            text: stimulus.content.text,
            attachments: stimulus.content.attachments,
            watch_ids: stimulus.watch_ids,
            blob_ids: stimulus.blob_ids,
            local_only: stimulus.local_only,
            metadata: BTreeMap::new(),
        };
        let accepted = match self
            .state
            .kernel
            .submit_stimulus(&self.principal.client_id, request)
            .await
        {
            Ok(accepted) => accepted,
            Err(error) => return self.send_error(error.reason, error.message).await,
        };
        self.state
            .remember_utterance(&accepted.utterance_id, &client_message_id);
        self.send_with(
            &ServerControlMessage::StimulusAccepted {
                utterance_id: accepted.utterance_id,
            },
            id,
        )
        .await
    }

    /// Sends one `error` frame; the connection stays open.
    async fn send_error(&mut self, reason: ErrorReason, message: impl Into<String>) -> bool {
        self.send(&ServerControlMessage::Error(ErrorPayload {
            reason,
            message: message.into(),
            field: None,
            supported_versions: None,
        }))
        .await
    }

    /// Passes one kernel event on, unless this connection may not see it.
    async fn forward(&mut self, sequenced: &SequencedEvent) {
        let Some(message) = self.convert(&sequenced.event).await else {
            return;
        };
        let Ok(envelope) = message.to_envelope(None, Some(sequenced.seq)) else {
            tracing::warn!("an event frame was not built");
            return;
        };
        match serde_json::to_string(&envelope) {
            Ok(text) => send_frame(&mut self.socket, Message::Text(text.into())).await,
            Err(error) => tracing::warn!(%error, "an event frame was not serialized"),
        }
    }

    /// The wire message one kernel event becomes, or `None` when a node-only
    /// connection may not see it (`docs/api.md` 3-2, least privilege).
    async fn convert(&mut self, event: &KernelEvent) -> Option<ServerControlMessage> {
        let message = match event {
            KernelEvent::TurnState {
                companion_id,
                turn_id,
                phase,
                failure,
            } => ServerControlMessage::TurnState(TurnStatePayload {
                companion_id: companion_id.clone(),
                turn_id: turn_id.clone(),
                phase: wire_phase(*phase),
                failure: failure.as_ref().map(wire_failure),
                origin_utterance_id: None,
                origin_client_id: None,
            }),
            KernelEvent::TurnDelta {
                companion_id,
                turn_id,
                phase,
                text,
            } => ServerControlMessage::TurnDelta(TurnDeltaPayload {
                companion_id: companion_id.clone(),
                turn_id: turn_id.clone(),
                origin_utterance_id: None,
                phase: match phase {
                    DeltaPhase::QuickReply => TurnStreamPhase::QuickReply,
                    DeltaPhase::Main => TurnStreamPhase::Main,
                },
                text: text.clone(),
                cleared: false,
            }),
            KernelEvent::TurnExpression {
                companion_id,
                turn_id,
                expressions,
            } => ServerControlMessage::TurnExpression(TurnExpressionPayload {
                companion_id: companion_id.clone(),
                turn_id: turn_id.clone(),
                origin_utterance_id: None,
                expressions: expressions.clone(),
            }),
            KernelEvent::ChatMessage { message } => {
                ServerControlMessage::ChatMessage(chat_payload(message))
            }
            KernelEvent::HistoryErased { companion_id } => ServerControlMessage::HistoryErased {
                companion_id: companion_id.clone(),
            },
            _ => self.area(event).await,
        };
        if !self.is_presence() && !visible_to_node(&message) {
            return None;
        }
        Some(message)
    }

    /// The whole-area resend one connection or residency change asks for
    /// (`docs/api.md` 3-3).
    async fn area(&mut self, event: &KernelEvent) -> ServerControlMessage {
        match event {
            KernelEvent::CompanionPlaced { .. } | KernelEvent::CompanionDismissed { .. } => {
                ServerControlMessage::StateCompanions {
                    companions: self.state.companions().await,
                }
            }
            _ => ServerControlMessage::StatePresences {
                presences: self.state.presences().await,
                voice_floor_client_id: self.state.connections.voice_floor(),
            },
        }
    }

    async fn send(&mut self, message: &ServerControlMessage) -> bool {
        self.send_with(message, None).await
    }

    async fn send_with(&mut self, message: &ServerControlMessage, id: Option<String>) -> bool {
        let Ok(envelope) = message.to_envelope(id, None) else {
            return true;
        };
        let Ok(text) = serde_json::to_string(&envelope) else {
            return true;
        };
        self.socket.send(Message::Text(text.into())).await.is_ok()
    }

    async fn close_with(&mut self, code: u16, reason: &'static str) {
        send_frame(
            &mut self.socket,
            Message::Close(Some(CloseFrame {
                code,
                reason: reason.into(),
            })),
        )
        .await;
    }
}

/// Whether a handshake or a loop step keeps the connection open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Keep reading.
    Continue,
    /// End the connection.
    Stop,
}

impl Step {
    /// The step one `true`/`false` handler answer corresponds to.
    fn of(keep_going: bool) -> Self {
        if keep_going {
            Self::Continue
        } else {
            Self::Stop
        }
    }

    /// Whether the connection stays open.
    fn keep_going(self) -> bool {
        matches!(self, Self::Continue)
    }
}

/// Sends one frame, treating a closed socket as the end of the conversation.
async fn send_frame(socket: &mut WebSocket, message: Message) {
    if socket.send(message).await.is_err() {
        tracing::debug!("a WebSocket frame could not be sent");
    }
}

/// Whether a node-only connection may see one message: its own tools and the
/// minimum safety flag, never dialogue, settings or confirmations.
fn visible_to_node(message: &ServerControlMessage) -> bool {
    matches!(
        message,
        ServerControlMessage::StateNodes { .. }
            | ServerControlMessage::StateGuard { .. }
            | ServerControlMessage::NodeInvoke(_)
            | ServerControlMessage::NodeCancel { .. }
            | ServerControlMessage::WatchSet { .. }
            | ServerControlMessage::StimulusAccepted { .. }
            | ServerControlMessage::Ping
            | ServerControlMessage::Pong
    )
}

/// The wire phase of a kernel phase.
fn wire_phase(phase: TurnPhase) -> WirePhase {
    match phase {
        TurnPhase::QuickReply => WirePhase::QuickReply,
        TurnPhase::Thinking => WirePhase::Thinking,
        TurnPhase::Speaking => WirePhase::Speaking,
        TurnPhase::Completed => WirePhase::Completed,
        TurnPhase::Stopped => WirePhase::Stopped,
        TurnPhase::Failed => WirePhase::Failed,
    }
}

/// The wire failure of a kernel failure.
fn wire_failure(failure: &TurnFailure) -> WireFailure {
    WireFailure {
        reason: ErrorReason::Internal,
        retracted_text: failure.retracted_text.clone(),
    }
}

/// The kernel declaration of one presence.
fn presence_declaration(caps: &PresenceCaps) -> PresenceDeclaration {
    PresenceDeclaration {
        audio_input: caps.audio.input,
        audio_output: caps.audio.output,
        interruptible: caps.audio.interruptible,
        approval_ui: caps.approval_ui,
        body: caps.body.clone().unwrap_or_default(),
        watch_kinds: Vec::new(),
    }
}

/// Reads one envelope from the socket, skipping transport-level keepalives.
async fn next_envelope(socket: &mut WebSocket, within: Duration) -> Result<RawEnvelope, Refusal> {
    let silent = || {
        Refusal::of(
            CLOSE_TIMEOUT,
            ErrorReason::Unauthorized,
            "no `hello` arrived in time",
        )
    };
    loop {
        let message = tokio::time::timeout(within, socket.recv())
            .await
            .map_err(|_| silent())?;
        match message {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str(text.as_str()).map_err(|error| {
                    Refusal::of(
                        CLOSE_UNAUTHORIZED,
                        ErrorReason::InvalidInput,
                        error.to_string(),
                    )
                });
            }
            Some(Ok(Message::Binary(_))) => {
                return Err(Refusal::of(
                    CLOSE_UNAUTHORIZED,
                    ErrorReason::InvalidInput,
                    "the control socket carries JSON only",
                ));
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Close(_)) | Err(_)) | None => {
                return Err(Refusal::of(
                    CLOSE_UNAUTHORIZED,
                    ErrorReason::Unauthorized,
                    "the socket closed before `hello`",
                ));
            }
        }
    }
}

/// Sends one `error` frame and closes with the refusal's code.
async fn refuse(mut socket: WebSocket, refusal: Refusal) {
    let error = ServerControlMessage::Error(ErrorPayload {
        message: refusal.message,
        reason: refusal.reason,
        field: None,
        supported_versions: Some(SUPPORTED_VERSIONS.to_vec()),
    });
    if let Ok(envelope) = error.to_envelope(None, None)
        && let Ok(text) = serde_json::to_string(&envelope)
    {
        send_frame(&mut socket, Message::Text(text.into())).await;
    }
    send_frame(
        &mut socket,
        Message::Close(Some(CloseFrame {
            code: refusal.code,
            reason: "refused".into(),
        })),
    )
    .await;
}

/// The one frame a voice `hello` became.
struct VoiceHello {
    client_id: ClientId,
    session_id: String,
}

/// `GET /v1/ws/voice`: the Voice WS, tied to one Control WS session.
async fn serve_voice(state: Arc<HostState>, mut socket: WebSocket, bearer: Option<String>) {
    let hello = match read_voice_hello(&mut socket, &state, bearer.as_deref()).await {
        Ok(hello) => hello,
        Err(refusal) => {
            refuse(socket, refusal).await;
            return;
        }
    };
    let Some(link) = state
        .connections
        .linked(&hello.client_id, &hello.session_id)
    else {
        refuse(
            socket,
            Refusal::of(
                CLOSE_FORBIDDEN,
                ErrorReason::Forbidden,
                format!(
                    "{} holds no control session {}",
                    hello.client_id, hello.session_id
                ),
            ),
        )
        .await;
        return;
    };
    let welcome = ServerVoiceMessage::Welcome(VoiceWelcomePayload {
        session_id: hello.session_id.clone(),
        supported_versions: SUPPORTED_VERSIONS.to_vec(),
    });
    if !send_voice(&mut socket, &welcome).await {
        return;
    }
    loop {
        tokio::select! {
            () = link.closed.cancelled() => {
                send_frame(
                    &mut socket,
                    Message::Close(Some(CloseFrame {
                        code: close_code::NORMAL,
                        reason: "the control session ended".into(),
                    })),
                )
                .await;
                return;
            }
            incoming = socket.recv() => {
                let Some(Ok(message)) = incoming else { return };
                if !on_voice_frame(&mut socket, message).await {
                    return;
                }
            }
        }
    }
}

/// One frame of a Voice WS connection; `false` ends it.
async fn on_voice_frame(socket: &mut WebSocket, message: Message) -> bool {
    match message {
        Message::Text(text) => on_voice_text(socket, text.as_str()).await,
        Message::Binary(bytes) => on_voice_audio(socket, &bytes).await,
        Message::Ping(_) | Message::Pong(_) => true,
        Message::Close(_) => false,
    }
}

/// One JSON control frame of a Voice WS connection.
async fn on_voice_text(socket: &mut WebSocket, text: &str) -> bool {
    let Ok(envelope) = serde_json::from_str::<RawEnvelope>(text) else {
        tracing::debug!("a voice frame was not JSON");
        return true;
    };
    match ClientVoiceMessage::from_envelope(envelope) {
        Ok(ClientVoiceMessage::Ping) => send_voice(socket, &ServerVoiceMessage::Pong).await,
        Ok(_) => true,
        Err(error) => {
            tracing::debug!(%error, "a voice frame was not understood");
            true
        }
    }
}

/// One audio frame, which must carry the fixed `EV` header.
async fn on_voice_audio(socket: &mut WebSocket, bytes: &[u8]) -> bool {
    if VoiceBinaryHeader::decode(bytes).is_ok() {
        return true;
    }
    send_frame(
        socket,
        Message::Close(Some(CloseFrame {
            code: close_code::PROTOCOL,
            reason: "malformed voice frame header".into(),
        })),
    )
    .await;
    false
}

/// Sends one voice control frame.
async fn send_voice(socket: &mut WebSocket, message: &ServerVoiceMessage) -> bool {
    let Ok(envelope) = message.to_envelope(None, None) else {
        return true;
    };
    let Ok(text) = serde_json::to_string(&envelope) else {
        return true;
    };
    socket.send(Message::Text(text.into())).await.is_ok()
}

/// Reads and authenticates the first frame of a Voice WS connection.
async fn read_voice_hello(
    socket: &mut WebSocket,
    state: &Arc<HostState>,
    bearer: Option<&str>,
) -> Result<VoiceHello, Refusal> {
    let envelope = next_envelope(socket, HELLO_TIMEOUT).await?;
    envelope.check_version().map_err(|error| {
        Refusal::of(
            CLOSE_UNAUTHORIZED,
            ErrorReason::UnsupportedVersion,
            error.to_string(),
        )
    })?;
    let message = ClientVoiceMessage::from_envelope(envelope).map_err(|error| {
        Refusal::of(
            CLOSE_UNAUTHORIZED,
            ErrorReason::InvalidInput,
            error.to_string(),
        )
    })?;
    let ClientVoiceMessage::Hello(hello) = message else {
        return Err(Refusal::of(
            CLOSE_UNAUTHORIZED,
            ErrorReason::InvalidInput,
            "the first voice frame must be `hello`",
        ));
    };
    let token = hello
        .auth
        .as_ref()
        .map(|auth| auth.token.clone())
        .or_else(|| bearer.map(str::to_owned))
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            Refusal::of(
                CLOSE_UNAUTHORIZED,
                ErrorReason::Unauthorized,
                "no bearer token was offered",
            )
        })?;
    let principal = state
        .auth
        .authenticate_bearer(&token)
        .await
        .ok_or_else(|| {
            Refusal::of(
                CLOSE_UNAUTHORIZED,
                ErrorReason::Unauthorized,
                "that token is not valid for this host",
            )
        })?;
    if principal.client_id != hello.client_id {
        return Err(Refusal::of(
            CLOSE_FORBIDDEN,
            ErrorReason::Forbidden,
            format!(
                "the token is bound to {}, not {}",
                principal.client_id, hello.client_id
            ),
        ));
    }
    if !principal.is_presence() {
        return Err(Refusal::of(
            CLOSE_FORBIDDEN,
            ErrorReason::Forbidden,
            "only a presence device may open the voice socket",
        ));
    }
    Ok(VoiceHello {
        client_id: hello.client_id,
        session_id: hello.session_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_domain::id::CompanionId;
    use ene_protocol::control::ServerControlMessage;

    #[test]
    fn a_node_only_connection_sees_only_its_own_area() {
        assert!(visible_to_node(&ServerControlMessage::StateGuard {
            interaction_pending: true,
        }));
        assert!(visible_to_node(&ServerControlMessage::Ping));
        assert!(!visible_to_node(&ServerControlMessage::StateSettings(
            Box::new(ene_protocol::control::StateSettingsPayload {
                connections: Vec::new(),
                model_assignments: Vec::new(),
                plugins: Vec::new(),
                last_checks: Vec::new(),
                presets: Vec::new(),
            })
        )));
        assert!(!visible_to_node(&ServerControlMessage::TurnState(
            TurnStatePayload {
                companion_id: CompanionId::from("ene"),
                turn_id: ene_domain::id::TurnId::new_uuid(),
                origin_utterance_id: None,
                origin_client_id: None,
                phase: WirePhase::Speaking,
                failure: None,
            }
        )));
    }

    #[test]
    fn the_refusal_codes_match_the_documented_ones() {
        assert_eq!(CLOSE_UNAUTHORIZED, 4001);
        assert_eq!(CLOSE_FORBIDDEN, 4003);
        assert_eq!(CLOSE_TIMEOUT, 4008);
    }
}
