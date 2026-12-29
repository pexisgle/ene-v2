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
use ene_domain::id::{ClientId, CompanionId};
use ene_domain::safety::{Stimulus, StimulusKind};
use ene_domain::types::{ClientRole, ErrorReason};
use ene_host_kernel::{
    ClientHello, DeltaPhase, EventResume, KernelEvent, NodeDeclaration, PresenceDeclaration,
    SequencedEvent, TurnFailure, TurnHandoff, TurnPhase,
};
use ene_protocol::control::{
    ClientControlMessage, ClientUpdatePayload, CompanionTarget, ErrorPayload, HelloPayload,
    NodeCaps, PresenceCaps, ReplyPayload, ServerControlMessage, StimulusAcceptedResult,
    StimulusEmitPayload, TurnDeltaPayload, TurnExpressionPayload, TurnFailure as WireFailure,
    TurnPhase as WirePhase, TurnStatePayload, TurnStreamPhase, WelcomeMode, WelcomePayload,
};
use ene_protocol::envelope::{
    CLOSE_FORBIDDEN, CLOSE_LAGGED, CLOSE_MESSAGE_TOO_BIG, CLOSE_REPLACED, CLOSE_SERVICE_RESTART,
    CLOSE_TIMEOUT, CLOSE_UNAUTHORIZED, CLOSE_UNSUPPORTED_DATA, CLOSE_UNSUPPORTED_VERSION,
    MAX_CONTROL_FRAME_BYTES, RawEnvelope, SUPPORTED_VERSIONS,
};
use ene_protocol::voice::{
    ClientVoiceMessage, ServerVoiceMessage, VoiceBinaryHeader, VoiceWelcomePayload,
};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// How long a client has to send its `hello` after the upgrade.
const HELLO_TIMEOUT: Duration = Duration::from_secs(3);
/// How often the host pings a client.
const PING_INTERVAL: Duration = Duration::from_secs(10);
/// How long a silent connection lives before it counts as gone.
const LIVENESS_TIMEOUT: Duration = Duration::from_secs(25);
/// How many `reply` frames one connection remembers so a resend of the same
/// `id` is answered from the map instead of being run twice
/// (`docs/api.md` 3-1, 返事（`reply`）).
const REMEMBERED_REPLIES: usize = 256;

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
    /// Cancelled when a newer connection of the same device replaces this one,
    /// or when this session is closed for good.
    closed: CancellationToken,
    /// The `reply` this connection already gave for each `id` it was sent.
    replies: Replies,
}

/// A bounded memory of the `reply` frames one connection has handed out, so a
/// client that resends a frame after a lost answer is answered from here and
/// the host does not run the frame twice (`docs/api.md` 3-1).
#[derive(Debug, Default)]
struct Replies {
    by_id: BTreeMap<String, ReplyPayload>,
    order: VecDeque<String>,
}

impl Replies {
    /// The reply already given for `id`, if this connection still remembers it.
    fn get(&self, id: &str) -> Option<ReplyPayload> {
        self.by_id.get(id).cloned()
    }

    /// Remembers one reply, forgetting the oldest once the map is full.
    fn insert(&mut self, id: String, reply: ReplyPayload) {
        if self.by_id.insert(id.clone(), reply).is_none() {
            self.order.push_back(id);
        }
        while self.order.len() > REMEMBERED_REPLIES {
            if let Some(oldest) = self.order.pop_front() {
                self.by_id.remove(&oldest);
            }
        }
    }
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
        closed: CancellationToken::new(),
        replies: Replies::default(),
    };
    if let Err(refusal) = session.start().await {
        refuse_control(session.socket, refusal).await;
        return;
    }
    match session.run().await {
        // A replaced session says nothing on the way out: the newer connection
        // of the same device has already taken its place.
        Departure::Replaced => {}
        Departure::Closed => session.depart().await,
    }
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
    let _handshake = begin_handshake(state)?;
    let envelope = next_envelope(socket, HELLO_TIMEOUT).await?;
    envelope.check_version().map_err(|error| {
        Refusal::of(
            CLOSE_UNSUPPORTED_VERSION,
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
    let roles = roles_of(hello.presence.as_ref(), hello.node.as_ref());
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

/// The roles a presence and node declaration amount to.
fn roles_of(presence: Option<&PresenceCaps>, node: Option<&NodeCaps>) -> Vec<ClientRole> {
    let mut roles = Vec::new();
    if presence.is_some() {
        roles.push(ClientRole::Presence);
    }
    if node.is_some() {
        roles.push(ClientRole::Node);
    }
    roles
}

/// A refusal as the typed payload both the `error` frame and a `reply` carry.
fn error_payload(reason: ErrorReason, message: impl Into<String>) -> ErrorPayload {
    ErrorPayload {
        reason,
        message: message.into(),
        field: None,
        supported_versions: None,
    }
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
        self.closed = self.state.connections.open(Connection {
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
    ///
    /// Only the session that still holds the registry entry disconnects the
    /// device: a stale session that closes after a newer connection of the same
    /// device reconnected must neither unregister nor disconnect that newer one.
    async fn depart(&mut self) {
        if !self
            .state
            .connections
            .close_session(&self.principal.client_id, &self.session_id)
        {
            return;
        }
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
            presence: self
                .presence
                .as_ref()
                .map(|presence| presence_declaration(presence, self.watch_kinds.clone())),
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

    /// The main loop: client frames, kernel events, replacement, shutdown and
    /// the keepalive.
    async fn run(&mut self) -> Departure {
        let mut ticker = tokio::time::interval(PING_INTERVAL);
        let mut last_seen = tokio::time::Instant::now();
        loop {
            if let Some(departure) = self.next_step(&mut ticker, &mut last_seen).await {
                return departure;
            }
        }
    }

    /// Waits for the next thing that happens and applies it; `Some` once the
    /// connection is over.
    async fn next_step(
        &mut self,
        ticker: &mut tokio::time::Interval,
        last_seen: &mut tokio::time::Instant,
    ) -> Option<Departure> {
        let step = tokio::select! {
            incoming = self.socket.recv() => {
                *last_seen = tokio::time::Instant::now();
                self.client_step(incoming).await
            }
            event = self.events.recv() => self.event_step(event).await,
            () = self.closed.cancelled() => return Some(self.replaced().await),
            () = self.state.shutdown.cancelled() => return Some(self.restarting().await),
            _ = ticker.tick() => self.keepalive_step(*last_seen).await,
        };
        if step.keep_going() {
            None
        } else {
            Some(Departure::Closed)
        }
    }

    /// Closes because a newer connection of the same device took this one's
    /// place (`docs/api.md` 3-1, `4004`).
    async fn replaced(&mut self) -> Departure {
        tracing::info!(
            client = %self.principal.client_id,
            "a newer connection of this device replaced this one"
        );
        self.close_with(CLOSE_REPLACED, "replaced by a newer connection")
            .await;
        Departure::Replaced
    }

    /// Closes because the host is going away (`docs/api.md` 3-1, `1012`).
    async fn restarting(&mut self) -> Departure {
        tracing::info!(client = %self.principal.client_id, "the host is stopping");
        self.close_with(CLOSE_SERVICE_RESTART, "the host is restarting")
            .await;
        Departure::Closed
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
            // The resend buffer is gone, so the frames after this point cannot
            // be reconstructed: close with `4009` and let the client reconnect
            // and take a fresh snapshot (`docs/api.md` 3-1).
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!(
                    missed,
                    client = %self.principal.client_id,
                    "a client fell behind the resend buffer; asking it to reconnect"
                );
                self.close_with(CLOSE_LAGGED, "the client fell behind the resend buffer")
                    .await;
                Step::Stop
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
                    CLOSE_UNSUPPORTED_DATA,
                    "the control socket carries JSON only",
                )
                .await;
                return false;
            }
            Message::Ping(_) | Message::Pong(_) => return true,
            Message::Close(_) => return false,
        };
        if text.len() > MAX_CONTROL_FRAME_BYTES {
            tracing::info!(
                client = %self.principal.client_id,
                bytes = text.len(),
                "a control frame was too large"
            );
            self.close_with(CLOSE_MESSAGE_TOO_BIG, "the frame is larger than 1 MiB")
                .await;
            return false;
        }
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
            self.close_with(CLOSE_UNSUPPORTED_VERSION, "unsupported protocol version")
                .await;
            return false;
        }
        let id = envelope.id.clone();
        // A frame resent under the same `id` is answered from memory and never
        // run a second time.
        if let Some(remembered) = id.as_deref().and_then(|id| self.replies.get(id)) {
            return self
                .send_with(&ServerControlMessage::Reply(remembered), id)
                .await;
        }
        let message = match ClientControlMessage::from_envelope(envelope) {
            Ok(message) => message,
            Err(error) => {
                let refusal = self
                    .reject(id.as_deref(), ErrorReason::InvalidInput, error.to_string())
                    .await;
                return self.answer(id, refusal).await;
            }
        };
        let outcome = self.dispatch(message, id.as_deref()).await;
        self.answer(id, outcome).await
    }

    /// Carries out one client message and answers what it was accepted with.
    ///
    /// Every frame in the table of `docs/api.md` 3-1 is handled here; `hello`
    /// is answered by `welcome` before this loop runs, so a second one is a
    /// refusal like any other.
    async fn dispatch(&mut self, message: ClientControlMessage, id: Option<&str>) -> Outcome {
        match message {
            ClientControlMessage::ClientUpdate(update) => self.on_update(update, id).await,
            ClientControlMessage::CompanionCall(target) => self.on_call(target, id).await,
            ClientControlMessage::CompanionDismiss(target) => self.on_dismiss(target, id).await,
            ClientControlMessage::StimulusEmit(stimulus) => self.on_stimulus(stimulus, id).await,
            ClientControlMessage::InteractionAnswer { interaction_id, .. }
            | ClientControlMessage::InteractionDefer { interaction_id } => {
                self.reject(
                    id,
                    ErrorReason::NotFound,
                    format!("interaction {interaction_id} is not waiting on this host"),
                )
                .await
            }
            ClientControlMessage::NodeResult { call_id, .. } => {
                tracing::debug!(%call_id, client = %self.principal.client_id, "a node result arrived");
                Ok(serde_json::json!({}))
            }
            ClientControlMessage::Ping => {
                self.send(&ServerControlMessage::Pong).await;
                Ok(serde_json::json!({}))
            }
            ClientControlMessage::Pong => Ok(serde_json::json!({})),
            ClientControlMessage::Hello(_) => {
                self.reject(
                    id,
                    ErrorReason::InvalidInput,
                    "`hello` may only be sent once",
                )
                .await
            }
        }
    }

    /// Answers one id-carrying frame with exactly one `reply`, or with nothing
    /// at all when the client attached no `id` (`docs/api.md` 3-1).
    async fn answer(&mut self, id: Option<String>, outcome: Outcome) -> bool {
        let Some(id) = id else {
            return true;
        };
        let reply = match outcome {
            Ok(result) => ReplyPayload {
                ok: true,
                result: Some(result),
                error: None,
            },
            Err(error) => ReplyPayload::err(error),
        };
        self.replies.insert(id.clone(), reply.clone());
        self.send_with(&ServerControlMessage::Reply(reply), Some(id))
            .await
    }

    /// Refuses one frame. A frame that carried an `id` is refused through the
    /// `reply` that `answer` sends; one that carried none gets the refusal as
    /// its own `error` frame, since nothing else would carry it.
    async fn reject(
        &mut self,
        id: Option<&str>,
        reason: ErrorReason,
        message: impl Into<String>,
    ) -> Outcome {
        let refusal = error_payload(reason, message);
        if id.is_none() {
            self.send(&ServerControlMessage::Error(refusal.clone()))
                .await;
        }
        Err(refusal)
    }

    /// Re-declares what this device holds without moving a companion.
    ///
    /// `presence`, `node` and `watch_kinds` replace what came before wholesale
    /// rather than being merged onto it; an omitted `label` keeps the current
    /// one (`docs/api.md` 3-2).
    async fn on_update(&mut self, update: ClientUpdatePayload, id: Option<&str>) -> Outcome {
        let ClientUpdatePayload {
            label,
            watch_kinds,
            presence,
            node,
        } = update;
        let roles = roles_of(presence.as_ref(), node.as_ref());
        if roles.is_empty() {
            return self
                .reject(
                    id,
                    ErrorReason::InvalidInput,
                    "a connection must keep the `presence` or `node` role",
                )
                .await;
        }
        if let Some(extra) = roles
            .iter()
            .find(|role| !self.principal.roles.contains(role))
        {
            return self
                .reject(
                    id,
                    ErrorReason::Forbidden,
                    format!("the token does not grant the {extra:?} role"),
                )
                .await;
        }
        self.presence = presence;
        self.node = node;
        self.roles = roles;
        self.watch_kinds = watch_kinds.unwrap_or_default();
        if let Some(label) = label {
            self.label = label;
        }
        let hello = self.hello();
        let client_id = hello.client_id.clone();
        if let Err(error) = self.state.kernel.update_client(hello).await {
            return self.reject(id, error.reason, error.message).await;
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
        Ok(serde_json::json!({}))
    }

    /// Moves a companion onto this presence, drawing the part of a reply that
    /// was already in flight (`docs/api.md` 3-2, コンパニオンの居場所).
    async fn on_call(&mut self, target: CompanionTarget, id: Option<&str>) -> Outcome {
        let client_id = self.principal.client_id.clone();
        let call = match self
            .state
            .kernel
            .call_companion_with_handoff(&client_id, &target.companion_id)
            .await
        {
            Ok(call) => call,
            Err(error) => return self.reject(id, error.reason, error.message).await,
        };
        self.state.place_companion(&target.companion_id, &client_id);
        if let Some(handoff) = call.handoff {
            self.send_handoff(&target.companion_id, handoff).await;
        }
        Ok(serde_json::json!({}))
    }

    /// Draws on this presence what a turn had already shown before it moved
    /// here: the display is cleared first, then the text produced so far.
    async fn send_handoff(&mut self, companion_id: &CompanionId, handoff: TurnHandoff) {
        let cleared = TurnDeltaPayload {
            companion_id: companion_id.clone(),
            turn_id: handoff.turn_id.clone(),
            origin_utterance_id: handoff.origin_utterance_id.clone(),
            phase: TurnStreamPhase::Main,
            text: String::new(),
            cleared: true,
        };
        self.send(&ServerControlMessage::TurnDelta(cleared)).await;
        if handoff.buffered_text.is_empty() {
            return;
        }
        let buffered = TurnDeltaPayload {
            companion_id: companion_id.clone(),
            turn_id: handoff.turn_id,
            origin_utterance_id: handoff.origin_utterance_id,
            phase: TurnStreamPhase::Main,
            text: handoff.buffered_text,
            cleared: false,
        };
        self.send(&ServerControlMessage::TurnDelta(buffered)).await;
    }

    /// Puts a companion to rest until the person calls it again.
    async fn on_dismiss(&mut self, target: CompanionTarget, id: Option<&str>) -> Outcome {
        let client_id = self.principal.client_id.clone();
        match self
            .state
            .kernel
            .dismiss_companion(&client_id, &target.companion_id)
            .await
        {
            Ok(_) => {
                self.state.release_companion(&target.companion_id);
                Ok(serde_json::json!({}))
            }
            Err(error) => self.reject(id, error.reason, error.message).await,
        }
    }

    /// Accepts one stimulus, answering the utterance it was stored as.
    ///
    /// `user.text` must carry an `id`, because resending it has to be accepted
    /// exactly once (`docs/api.md` 3-4).
    async fn on_stimulus(&mut self, stimulus: StimulusEmitPayload, id: Option<&str>) -> Outcome {
        let client_message_id = match id {
            Some(id) => id.to_owned(),
            None if stimulus.kind == StimulusKind::UserText => {
                return self
                    .reject(
                        id,
                        ErrorReason::InvalidInput,
                        "`user.text` must carry an `id` so a resend is accepted once",
                    )
                    .await;
            }
            None => uuid::Uuid::new_v4().to_string(),
        };
        let request = Stimulus {
            id: client_message_id.clone(),
            kind: stimulus.kind,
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
        let images = match self.state.blobs.images(&request.blob_ids, &self.principal) {
            Ok(images) => images,
            Err(error) => {
                return self
                    .reject(id, error.payload.reason, error.payload.message)
                    .await;
            }
        };
        let accepted = match self
            .state
            .kernel
            .submit_stimulus(&self.principal.client_id, request, images)
            .await
        {
            Ok(accepted) => accepted,
            Err(error) => return self.reject(id, error.reason, error.message).await,
        };
        self.state
            .remember_utterance(&accepted.utterance_id, &client_message_id);
        match serde_json::to_value(StimulusAcceptedResult {
            utterance_id: accepted.utterance_id,
        }) {
            Ok(result) => Ok(result),
            Err(error) => Err(error_payload(ErrorReason::Internal, error.to_string())),
        }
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
        if !self.may_see(&sequenced.event) {
            return;
        }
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

    /// Whether this connection is one `docs/api.md` 3-9 delivers this event to.
    ///
    /// A reply in progress is drawn by the presence holding that companion
    /// alone; the confirmed message, the turn's state, the whole areas and an
    /// erasure go to every presence.
    fn may_see(&self, event: &KernelEvent) -> bool {
        match event {
            KernelEvent::TurnDelta { companion_id, .. }
            | KernelEvent::TurnExpression { companion_id, .. } => self
                .state
                .resident_of(companion_id)
                .is_some_and(|holder| holder == self.principal.client_id),
            _ => true,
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

/// What one client frame was accepted as: the `result` its `reply` carries, or
/// the typed refusal that goes back instead (`docs/api.md` 3-1).
type Outcome = Result<serde_json::Value, ErrorPayload>;

/// How a Control WS connection ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Departure {
    /// The socket closed, the client went silent, or the host is stopping.
    Closed,
    /// A newer connection of the same device took this one's place, so this
    /// session must not unregister the device the newer one now holds.
    Replaced,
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
        TurnPhase::Yielded => WirePhase::Yielded,
    }
}

/// The wire failure of a kernel failure.
fn wire_failure(failure: &TurnFailure) -> WireFailure {
    WireFailure {
        reason: failure.kind,
        retracted_text: failure.retracted_text.clone(),
    }
}

/// The kernel declaration of one presence, carrying the kinds it watches as
/// well as its body capabilities.
fn presence_declaration(caps: &PresenceCaps, watch_kinds: Vec<String>) -> PresenceDeclaration {
    PresenceDeclaration {
        audio_input: caps.audio.input,
        audio_output: caps.audio.output,
        interruptible: caps.audio.interruptible,
        approval_ui: caps.approval_ui,
        body: caps.body.clone().unwrap_or_default(),
        watch_kinds,
    }
}

/// Takes one of the bounded handshake permits, or refuses the socket when too
/// many unauthenticated connections already wait for their `hello`.
///
/// The permit is dropped as soon as the handshake ends, either way.
fn begin_handshake(state: &HostState) -> Result<OwnedSemaphorePermit, Refusal> {
    state.handshakes.clone().try_acquire_owned().map_err(|_| {
        Refusal::of(
            CLOSE_UNAUTHORIZED,
            ErrorReason::RateLimited,
            format!(
                "{} connections already wait for their `hello`",
                crate::state::MAX_PENDING_HANDSHAKES
            ),
        )
    })
}

/// Reads one envelope from the socket, skipping transport-level keepalives.
///
/// One deadline covers the whole wait, so a stream of Ping or Pong frames
/// cannot stretch the handshake; and a frame over the Control WS bound is
/// refused before it is parsed.
async fn next_envelope(socket: &mut WebSocket, within: Duration) -> Result<RawEnvelope, Refusal> {
    let deadline = tokio::time::Instant::now() + within;
    let silent = || {
        Refusal::of(
            CLOSE_TIMEOUT,
            ErrorReason::Unauthorized,
            "no `hello` arrived in time",
        )
    };
    loop {
        let message = tokio::time::timeout_at(deadline, socket.recv())
            .await
            .map_err(|_| silent())?;
        match message {
            Some(Ok(Message::Text(text))) => {
                if text.len() > MAX_CONTROL_FRAME_BYTES {
                    return Err(Refusal::of(
                        CLOSE_MESSAGE_TOO_BIG,
                        ErrorReason::InvalidInput,
                        "the frame is larger than 1 MiB",
                    ));
                }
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
    let _handshake = begin_handshake(state)?;
    let envelope = next_envelope(socket, HELLO_TIMEOUT).await?;
    envelope.check_version().map_err(|error| {
        Refusal::of(
            CLOSE_UNSUPPORTED_VERSION,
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
    fn the_close_codes_are_the_shared_ones() {
        assert_eq!(CLOSE_UNAUTHORIZED, 4001);
        assert_eq!(CLOSE_FORBIDDEN, 4003);
        assert_eq!(CLOSE_REPLACED, 4004);
        assert_eq!(CLOSE_UNSUPPORTED_VERSION, 4006);
        assert_eq!(CLOSE_TIMEOUT, 4008);
        assert_eq!(CLOSE_LAGGED, 4009);
        assert_eq!(CLOSE_UNSUPPORTED_DATA, 1003);
        assert_eq!(CLOSE_MESSAGE_TOO_BIG, 1009);
        assert_eq!(CLOSE_SERVICE_RESTART, 1012);
        assert_eq!(MAX_CONTROL_FRAME_BYTES, 1024 * 1024);
    }

    #[test]
    fn a_presence_declaration_carries_the_kinds_it_watches() {
        let caps = PresenceCaps {
            audio: ene_protocol::control::PresenceAudioCaps {
                input: false,
                output: true,
                interruptible: true,
            },
            approval_ui: true,
            body: None,
        };
        let declaration = presence_declaration(&caps, vec!["window.focus".to_owned()]);
        assert_eq!(
            declaration.watch_kinds,
            vec!["window.focus".to_owned()],
            "the kinds a presence watches reach the kernel with its caps"
        );
        assert!(declaration.audio_output, "the audio caps still arrive");
    }

    #[test]
    fn a_remembered_reply_is_answered_from_the_map_and_the_map_stays_bounded() {
        let mut replies = Replies::default();
        let first = ReplyPayload::err(error_payload(ErrorReason::NotFound, "no"));
        replies.insert("first".to_owned(), first.clone());
        assert_eq!(replies.get("first"), Some(first));
        for index in 0..REMEMBERED_REPLIES + 8 {
            replies.insert(
                format!("id-{index}"),
                ReplyPayload::err(error_payload(ErrorReason::Internal, "later")),
            );
        }
        assert!(
            replies.get("first").is_none(),
            "the oldest reply is forgotten first"
        );
        assert!(replies.order.len() <= REMEMBERED_REPLIES);
        assert_eq!(
            replies.by_id.len(),
            replies.order.len(),
            "the order and the map never drift apart"
        );
    }
}
