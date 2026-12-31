//! The Control WS (`/v1/ws/control`), per `docs/api.md` section 3.
//!
//! The socket authenticates itself: the `Authorization: Bearer` header of the
//! upgrade, or `hello.auth.token` inside three seconds. It then declares its
//! roles, receives `welcome` with a session id of its own, and from then on
//! carries JSON only — a binary frame is a protocol violation. Every connection
//! starts from one snapshot and is told only what happens after it. What the
//! person does is sent over HTTP; the socket carries what only a connection can
//! (`hello`, `client.update`, `node.event` and the keepalive).

use crate::server::auth::AuthPrincipal;
use crate::server::http::chat;
use crate::server::state::{Area, Connection, HostState};
use axum::{
    extract::{
        State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::HeaderMap,
    response::Response,
};
use ene_domain::safety::StimulusKind;
use ene_domain::types::{BodyCatalog, ClientRole, ErrorReason};
use ene_host_kernel::{ClientHello, Frame};
use ene_protocol::control::{
    ClientControlMessage, ClientUpdatePayload, ErrorPayload, HelloPayload, PresenceCaps,
    ReplyPayload, ServerControlMessage, StimulusInput, WelcomePayload,
};
use ene_protocol::envelope::{
    CLOSE_FORBIDDEN, CLOSE_LAGGED, CLOSE_MESSAGE_TOO_BIG, CLOSE_REPLACED, CLOSE_SERVICE_RESTART,
    CLOSE_STATE_UNAVAILABLE, CLOSE_TIMEOUT, CLOSE_UNAUTHORIZED, CLOSE_UNSUPPORTED_DATA,
    CLOSE_UNSUPPORTED_VERSION, MAX_CONTROL_FRAME_BYTES, RawEnvelope, SUPPORTED_VERSIONS,
};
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

/// `GET /v1/ws/control`: the Control WS.
pub async fn control(
    State(state): State<Arc<HostState>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let bearer = crate::server::auth::middleware::bearer_token(&headers);
    upgrade.on_upgrade(move |socket| async move {
        serve_control(state, socket, bearer).await;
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

    /// The refusal of a state this host could not read: the client is told, and
    /// the socket closes with `1011` so it reconnects instead of showing an
    /// empty world.
    fn unreadable(error: impl std::fmt::Display) -> Self {
        Self::of(
            CLOSE_STATE_UNAVAILABLE,
            ErrorReason::Internal,
            error.to_string(),
        )
    }
}

/// One accepted Control WS connection.
struct Session {
    state: Arc<HostState>,
    socket: WebSocket,
    /// The device the token is bound to, and the roles it granted.
    principal: AuthPrincipal,
    /// What this connection declared, as the kernel holds it.
    hello: ClientHello,
    /// The session id this connection was given, fresh every time.
    session_id: String,
    /// The frames sent after the snapshot this connection started from.
    frames: broadcast::Receiver<Frame>,
    /// The newest message sequence the snapshot already carried, so a
    /// `chat.message` frame it covers is not delivered twice.
    newest_seq: u64,
    /// The `id` of the frame being handled, which its `reply` answers and which
    /// is absent on a frame the client may not hear back about.
    frame_id: Option<String>,
    /// Cancelled when a newer connection of the same device replaces this one,
    /// or when this session is closed for good.
    closed: CancellationToken,
}

/// Reads the `hello`, authenticates the device, answers `welcome` and syncs.
async fn serve_control(state: Arc<HostState>, mut socket: WebSocket, bearer: Option<String>) {
    let (principal, hello) = match read_hello(&mut socket, &state, bearer.as_deref()).await {
        Ok(declaration) => declaration,
        Err(refusal) => {
            refuse(socket, refusal).await;
            return;
        }
    };
    let mut session = Session {
        // Replaced with the subscription the snapshot is built from, so nothing
        // between the two is read or missed.
        frames: state.kernel.subscribe().frames,
        session_id: uuid::Uuid::new_v4().to_string(),
        state: state.clone(),
        socket,
        principal,
        hello,
        newest_seq: 0,
        frame_id: None,
        closed: CancellationToken::new(),
    };
    if let Err(refusal) = session.start().await {
        // The declaration already reached the kernel, so a connection that
        // never started leaves the same way a closed one does.
        session.depart().await;
        refuse(session.socket, refusal).await;
        return;
    }
    match session.run().await {
        // A replaced session says nothing on the way out: the newer connection
        // of the same device has already taken its place.
        Departure::Replaced => {}
        Departure::Closed => session.depart().await,
    }
}

/// Reads and checks the first frame of a Control WS connection.
async fn read_hello(
    socket: &mut WebSocket,
    state: &Arc<HostState>,
    bearer: Option<&str>,
) -> Result<(AuthPrincipal, ClientHello), Refusal> {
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
    let ClientControlMessage::Hello(hello) = message else {
        return Err(Refusal::of(
            CLOSE_UNAUTHORIZED,
            ErrorReason::InvalidInput,
            "the first frame must be `hello`",
        ));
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
    let roles = declared_roles(
        Refusal::of(
            CLOSE_FORBIDDEN,
            ErrorReason::Forbidden,
            "a connection must declare the `presence` or `node` role",
        ),
        hello.presence.as_ref(),
        hello.node.is_some(),
        &principal.roles,
    )?;
    let declaration = ClientHello {
        client_id: hello.client_id,
        label: hello.label,
        roles,
        presence: body_of(hello.presence),
        node: hello.node.is_some(),
    };
    Ok((principal, declaration))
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

/// The roles one declaration grants, refused when it names none (`none`, the
/// refusal of an empty declaration, which a `hello` forbids and an update
/// answers in its `reply`) or one the token never granted.
fn declared_roles(
    none: Refusal,
    presence: Option<&PresenceCaps>,
    node: bool,
    granted: &[ClientRole],
) -> Result<Vec<ClientRole>, Refusal> {
    let mut roles = Vec::new();
    if presence.is_some() {
        roles.push(ClientRole::Presence);
    }
    if node {
        roles.push(ClientRole::Node);
    }
    if roles.is_empty() {
        return Err(none);
    }
    match roles.iter().find(|role| !granted.contains(role)) {
        Some(extra) => Err(Refusal::of(
            CLOSE_FORBIDDEN,
            ErrorReason::Forbidden,
            format!("the token does not grant the {extra:?} role"),
        )),
        None => Ok(roles),
    }
}

/// The body a presence can play, as the kernel holds it: `Some` for a presence
/// even when it declares no expression, and `None` for a device without one.
fn body_of(presence: Option<PresenceCaps>) -> Option<BodyCatalog> {
    presence.map(|caps| caps.body.unwrap_or_default())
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
    /// Answers `welcome`, subscribes, and sends the state this connection
    /// starts from.
    async fn start(&mut self) -> Result<(), Refusal> {
        // The declaration is registered before `welcome` goes out, so a client
        // that acts on `welcome` never races the kernel's own writes.
        self.join_kernel().await?;
        self.send(&ServerControlMessage::Welcome(WelcomePayload {
            session_id: self.session_id.clone(),
            supported_versions: SUPPORTED_VERSIONS.to_vec(),
        }))
        .await;
        // Subscribed after `welcome` and before the rows are read, so the state
        // below is complete and the frames after it are exactly the rest. A
        // node-only connection is sent none of it (`docs/api.md` 3-2).
        let subscription = self.state.kernel.subscribe();
        if self.is_presence() {
            let (snapshot, newest_seq) = self
                .state
                .snapshot(&subscription)
                .await
                .map_err(Refusal::unreadable)?;
            self.newest_seq = newest_seq;
            self.send(&ServerControlMessage::StateSnapshot(Box::new(snapshot)))
                .await;
            let settings = self.state.settings().await.map_err(Refusal::unreadable)?;
            self.send(&ServerControlMessage::StateSettings(Box::new(settings)))
                .await;
        }
        self.frames = subscription.frames;
        Ok(())
    }

    /// Registers the declaration with the kernel and this process's registry.
    ///
    /// The registry and the kernel move together under one lock, so the
    /// clean-up of a socket that reconnects never unregisters its successor.
    async fn join_kernel(&mut self) -> Result<(), Refusal> {
        let closed = {
            let _ordered = self.state.sessions.lock().await;
            self.state
                .kernel
                .connect_client(self.hello.clone())
                .await
                .map_err(|error| Refusal::of(CLOSE_FORBIDDEN, error.reason, error.message))?;
            self.state.connections.open(Connection {
                client_id: self.principal.client_id.clone(),
                roles: self.hello.roles.clone(),
                session_id: self.session_id.clone(),
                closed: CancellationToken::new(),
            })
        };
        self.closed = closed;
        if self.is_node() {
            self.state.announce(Area::Nodes).await;
        }
        Ok(())
    }

    /// Lets the kernel and the registry know this device is gone.
    ///
    /// Only the session that still holds the registry entry disconnects the
    /// device: a stale session that closes after a newer connection of the same
    /// device reconnected must neither unregister nor disconnect that newer one.
    /// When `disconnect_grace > 0` and the host is not shutting down, the
    /// kernel keeps residency and node state until the grace period elapses
    /// without a reconnect (`docs/api.md` 3-3).
    async fn depart(&mut self) {
        let (is_node, grace) = {
            let _ordered = self.state.sessions.lock().await;
            if !self
                .state
                .connections
                .close_session(&self.principal.client_id, &self.session_id)
            {
                return;
            }
            let is_node = self.is_node();
            if self.state.disconnect_grace.is_zero() || self.state.shutdown.is_cancelled() {
                if let Err(error) = self
                    .state
                    .kernel
                    .disconnect_client(&self.principal.client_id)
                    .await
                {
                    tracing::debug!(%error, "the client was already gone from the kernel");
                }
                (is_node, None)
            } else {
                let grace = self
                    .state
                    .connections
                    .start_grace(&self.principal.client_id);
                (is_node, Some(grace))
            }
        };
        let Some(grace) = grace else {
            if is_node {
                self.state.announce(Area::Nodes).await;
            }
            return;
        };
        let state = self.state.clone();
        let client_id = self.principal.client_id.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(state.disconnect_grace) => {
                    // The registry is read under the same lock a reconnect
                    // takes, so a device that came back keeps its residency.
                    let _ordered = state.sessions.lock().await;
                    if grace.is_cancelled() {
                        return;
                    }
                    state.connections.finish_grace(&client_id);
                    if let Err(error) = state.kernel.disconnect_client(&client_id).await {
                        tracing::debug!(%error, "the client was already gone from the kernel");
                    }
                    drop(_ordered);
                    if is_node {
                        state.announce(Area::Nodes).await;
                    }
                }
                () = grace.cancelled() => {}
                () = state.shutdown.cancelled() => {
                    state.connections.cancel_grace(&client_id);
                }
            }
        });
    }

    fn is_presence(&self) -> bool {
        self.hello.roles.contains(&ClientRole::Presence)
    }

    fn is_node(&self) -> bool {
        self.hello.roles.contains(&ClientRole::Node)
    }

    /// The main loop: client frames, kernel frames, replacement, shutdown and
    /// the keepalive. `Some` once the connection is over.
    async fn run(&mut self) -> Departure {
        let mut ticker = tokio::time::interval(PING_INTERVAL);
        let mut last_seen = tokio::time::Instant::now();
        loop {
            let departure = tokio::select! {
                incoming = self.socket.recv() => {
                    last_seen = tokio::time::Instant::now();
                    self.client_step(incoming).await
                }
                frame = self.frames.recv() => self.frame_step(frame).await,
                () = self.closed.cancelled() => Some(self.replaced().await),
                () = self.state.shutdown.cancelled() => Some(self.restarting().await),
                _ = ticker.tick() => self.keepalive_step(last_seen).await,
            };
            if let Some(departure) = departure {
                return departure;
            }
        }
    }

    /// Closes because a newer connection of the same device took this one's
    /// place (`docs/api.md` 3-1, `4004`).
    async fn replaced(&mut self) -> Departure {
        tracing::info!(client = %self.principal.client_id, "a newer connection replaced this one");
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
    async fn client_step(
        &mut self,
        incoming: Option<Result<Message, axum::Error>>,
    ) -> Option<Departure> {
        let Some(Ok(message)) = incoming else {
            return Some(Departure::Closed);
        };
        if self.on_frame(message).await {
            None
        } else {
            Some(Departure::Closed)
        }
    }

    /// One broadcast kernel frame.
    async fn frame_step(
        &mut self,
        frame: Result<Frame, broadcast::error::RecvError>,
    ) -> Option<Departure> {
        match frame {
            Ok(frame) => {
                self.forward(&frame).await;
                None
            }
            // The buffer is gone, so the frames after this point cannot be
            // reconstructed: close with `4009` and let the client reconnect
            // and take a fresh snapshot (`docs/api.md` 3-1).
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!(
                    missed,
                    client = %self.principal.client_id,
                    "a client fell behind the frame buffer; asking it to reconnect"
                );
                self.close_with(CLOSE_LAGGED, "the client fell behind the frame buffer")
                    .await;
                Some(Departure::Closed)
            }
            Err(broadcast::error::RecvError::Closed) => Some(Departure::Closed),
        }
    }

    /// The keepalive: ping, and give up on a client that stopped answering.
    async fn keepalive_step(&mut self, last_seen: tokio::time::Instant) -> Option<Departure> {
        if last_seen.elapsed() > LIVENESS_TIMEOUT {
            tracing::info!(client = %self.principal.client_id, "a silent connection was closed");
            return Some(Departure::Closed);
        }
        if self.send(&ServerControlMessage::Ping).await {
            None
        } else {
            Some(Departure::Closed)
        }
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
            // The `id` itself could not be read, so no `reply` can carry this.
            Err(error) => {
                let refusal = error_payload(ErrorReason::InvalidInput, error.to_string());
                return self.send(&ServerControlMessage::Error(refusal)).await;
            }
        };
        if let Err(error) = envelope.check_version() {
            let mut refusal = error_payload(ErrorReason::UnsupportedVersion, error.to_string());
            refusal.supported_versions = Some(SUPPORTED_VERSIONS.to_vec());
            self.send(&ServerControlMessage::Error(refusal)).await;
            self.close_with(CLOSE_UNSUPPORTED_VERSION, "unsupported protocol version")
                .await;
            return false;
        }
        self.frame_id = envelope.id.clone();
        let outcome = match ClientControlMessage::from_envelope(envelope) {
            Ok(message) => self.dispatch(message).await,
            Err(error) => {
                self.reject(ErrorReason::InvalidInput, error.to_string())
                    .await
            }
        };
        self.answer(outcome).await
    }

    /// Carries out one client message.
    ///
    /// Only what a connection itself holds is here: its declaration, its node's
    /// events, and the keepalive. Everything the person does goes over HTTP
    /// (`docs/api.md` 3-4).
    async fn dispatch(&mut self, message: ClientControlMessage) -> Outcome {
        match message {
            ClientControlMessage::ClientUpdate(update) => self.on_update(update).await,
            ClientControlMessage::NodeEvent(input) => self.on_node_event(input).await,
            ClientControlMessage::Ping => {
                self.send(&ServerControlMessage::Pong).await;
                Ok(())
            }
            ClientControlMessage::Pong => Ok(()),
            ClientControlMessage::Hello(_) => {
                self.reject(ErrorReason::InvalidInput, "`hello` may only be sent once")
                    .await
            }
        }
    }

    /// Answers one id-carrying frame with exactly one `reply`, or with nothing
    /// at all when the client attached no `id` (`docs/api.md` 3-1).
    async fn answer(&mut self, outcome: Outcome) -> bool {
        let Some(id) = self.frame_id.take() else {
            return true;
        };
        let reply = match outcome {
            Ok(()) => ReplyPayload::ok(),
            Err(error) => ReplyPayload::err(error),
        };
        self.send_with(&ServerControlMessage::Reply(reply), Some(id))
            .await
    }

    /// Refuses one frame. A frame that carried an `id` is refused through the
    /// `reply` that `answer` sends; one that carried none gets the refusal as
    /// its own `error` frame, since nothing else would carry it.
    async fn reject(&mut self, reason: ErrorReason, message: impl Into<String>) -> Outcome {
        self.reject_payload(error_payload(reason, message)).await
    }

    /// Re-declares what this device holds without moving a companion.
    ///
    /// `presence` and `node` replace what came before wholesale rather than
    /// being merged onto it; an omitted `label` keeps the current one
    /// (`docs/api.md` 3-2).
    async fn on_update(&mut self, update: ClientUpdatePayload) -> Outcome {
        let ClientUpdatePayload {
            label,
            presence,
            node,
        } = update;
        let roles = match declared_roles(
            Refusal::of(
                CLOSE_FORBIDDEN,
                ErrorReason::InvalidInput,
                "a connection must keep the `presence` or `node` role",
            ),
            presence.as_ref(),
            node.is_some(),
            &self.principal.roles,
        ) {
            Ok(roles) => roles,
            Err(refusal) => return self.reject(refusal.reason, refusal.message).await,
        };
        let was_node = self.is_node();
        self.hello.roles = roles;
        self.hello.presence = body_of(presence);
        self.hello.node = node.is_some();
        if let Some(label) = label {
            self.hello.label = label;
        }
        let client_id = self.principal.client_id.clone();
        if let Err(error) = self.state.kernel.update_client(self.hello.clone()).await {
            return self.reject(error.reason, error.message).await;
        }
        self.state
            .connections
            .set_roles(&client_id, self.hello.roles.clone());
        // A device that gives the role up is as much news as one that takes it.
        if self.is_node() || was_node {
            self.state.announce(Area::Nodes).await;
        }
        Ok(())
    }

    /// Accepts one event from this device's node.
    ///
    /// The kind is `node.event` whatever the payload says, and the id is the
    /// host's, so a node cannot name the person's words nor a sentence to be
    /// answered twice (`docs/api.md` 3-4).
    async fn on_node_event(&mut self, input: StimulusInput) -> Outcome {
        match chat::submit(
            &self.state,
            &self.principal,
            StimulusKind::NodeEvent,
            input,
            None,
            Vec::new(),
        )
        .await
        {
            Ok(()) => Ok(()),
            Err(error) => self.reject_payload(error.payload).await,
        }
    }

    /// Refuses one frame with a payload that is already typed.
    async fn reject_payload(&mut self, refusal: ErrorPayload) -> Outcome {
        if self.frame_id.is_none() {
            self.send(&ServerControlMessage::Error(refusal.clone()))
                .await;
        }
        Err(refusal)
    }

    /// Passes one kernel frame on, unless this connection may not see it.
    ///
    /// Only three things decide that: who the frame is addressed to, whether a
    /// node-only connection may see it, and whether the snapshot already
    /// carried the message it names.
    async fn forward(&mut self, frame: &Frame) {
        if frame
            .to
            .as_ref()
            .is_some_and(|to| to != &self.principal.client_id)
        {
            return;
        }
        if !self.is_presence() && !visible_to_node(&frame.message) {
            return;
        }
        if let ServerControlMessage::ChatMessage(message) = &frame.message
            && message.seq <= self.newest_seq
        {
            return;
        }
        self.send(&frame.message).await;
    }

    async fn send(&mut self, message: &ServerControlMessage) -> bool {
        self.send_with(message, None).await
    }

    async fn send_with(&mut self, message: &ServerControlMessage, id: Option<String>) -> bool {
        let Some(text) = text_of(message, id) else {
            tracing::warn!("a message was not built");
            return true;
        };
        write(&mut self.socket, Message::Text(text.into())).await
    }

    async fn close_with(&mut self, code: u16, reason: &'static str) {
        write(&mut self.socket, close_frame(code, reason)).await;
    }
}

/// What one client frame was accepted as: nothing, or the typed refusal that
/// goes back instead (`docs/api.md` 3-1).
type Outcome = Result<(), ErrorPayload>;

/// How a Control WS connection ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Departure {
    /// The socket closed, the client went silent, or the host is stopping.
    Closed,
    /// A newer connection of the same device took this one's place, so this
    /// session must not unregister the device the newer one now holds.
    Replaced,
}

/// One message as the text the socket carries.
fn text_of(message: &ServerControlMessage, id: Option<String>) -> Option<String> {
    let envelope = message.to_envelope(id).ok()?;
    serde_json::to_string(&envelope).ok()
}

/// One close frame with its code.
fn close_frame(code: u16, reason: &'static str) -> Message {
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }))
}

/// Writes one frame, treating a closed socket as the end of the conversation.
async fn write(socket: &mut WebSocket, message: Message) -> bool {
    if socket.send(message).await.is_err() {
        tracing::debug!("a WebSocket frame could not be sent");
        return false;
    }
    true
}

/// Whether a node-only connection may see one message: never dialogue, settings
/// or the state lists (`docs/api.md` 3-9).
fn visible_to_node(message: &ServerControlMessage) -> bool {
    matches!(
        message,
        ServerControlMessage::Ping | ServerControlMessage::Pong
    )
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
                crate::server::state::MAX_PENDING_HANDSHAKES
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

/// Logs one refusal and closes the socket with the typed `error` frame.
async fn refuse(mut socket: WebSocket, refusal: Refusal) {
    tracing::info!(
        reason = ?refusal.reason,
        message = %refusal.message,
        "a control connection was refused"
    );
    let error = ServerControlMessage::Error(ErrorPayload {
        message: refusal.message,
        reason: refusal.reason,
        field: None,
        supported_versions: Some(SUPPORTED_VERSIONS.to_vec()),
    });
    if let Some(text) = text_of(&error, None) {
        write(&mut socket, Message::Text(text.into())).await;
    }
    write(&mut socket, close_frame(refusal.code, "refused")).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_presence_declaration_carries_the_body_it_can_play() {
        let caps = PresenceCaps {
            body: Some(BodyCatalog {
                expressions: vec!["happy".to_owned()],
                motions: Vec::new(),
                looks: Vec::new(),
                effects: Vec::new(),
            }),
        };
        assert_eq!(
            body_of(Some(caps)).map(|body| body.expressions),
            Some(vec!["happy".to_owned()]),
            "the body a presence can play reaches the kernel with its caps"
        );
        assert!(
            body_of(Some(PresenceCaps::default())).is_some_and(|body| body.is_empty()),
            "a presence that declares none plays nothing, but stays a presence"
        );
        assert!(
            body_of(None).is_none(),
            "a device without one is no presence"
        );
    }
}
