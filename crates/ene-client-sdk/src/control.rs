#![forbid(unsafe_code)]

//! The Control WS client (`/v1/ws/control`), per `docs/api.md` section 3.
//!
//! [`ControlSession::connect`] upgrades the socket, sends the `hello` that
//! declares the token, the `client_id` and the roles, and waits for the
//! host's `welcome` (a typed [`SdkError`] on an `error` frame). From then on
//! [`ControlSession::recv`] hands over each JSON frame together with its raw
//! envelope, answers `ping` with `pong`, and rejects binary frames — the
//! Control WS is pure JSON text (`docs/api.md` section 3). A reconnect is a
//! fresh `connect`: the host answers with a new session id, a snapshot and
//! only what happens after it.

use ene_domain::id::ClientId;
use ene_protocol::control::{
    ClientControlMessage, HelloAuth, HelloPayload, NodeCaps, PresenceCaps, ServerControlMessage,
    WelcomePayload,
};
use ene_protocol::envelope::{PROTOCOL_VERSION, RawEnvelope};
use reqwest_websocket::WebSocket;
use url::Url;

use crate::http::{RemoteError, SdkError};
use crate::ws::{self, Incoming};

/// The path of the Control WS endpoint.
pub const CONTROL_WS_PATH: &str = "/v1/ws/control";

/// Everything one Control WS connection declares about itself.
#[derive(Clone, Debug)]
pub struct ControlConfig {
    /// The host's base URL; `http(s)://` is converted to `ws(s)://`.
    pub base_url: Url,
    /// The device token, sent as the upgrade Bearer header and as `hello.auth`.
    pub token: String,
    /// The stable id the token is bound to.
    pub client_id: ClientId,
    /// The display name the host shows for this device.
    pub label: String,
    /// The event kinds this client can watch (`watch.set` matches against them).
    pub watch_kinds: Vec<String>,
    /// The `presence` role declaration, when this client is a presence.
    pub presence: Option<PresenceCaps>,
    /// The `node` role declaration, when this client is a node.
    pub node: Option<NodeCaps>,
}

/// One authenticated Control WS connection.
#[derive(Debug)]
pub struct ControlSession {
    socket: WebSocket,
    welcome: WelcomePayload,
}

impl ControlSession {
    /// Connects and declares the config's roles. Every connection is a fresh
    /// session, so a reconnect uses this too.
    pub async fn connect(config: &ControlConfig) -> Result<Self, SdkError> {
        let mut socket = ws::connect(&config.base_url, CONTROL_WS_PATH, &config.token).await?;
        let hello = ClientControlMessage::Hello(HelloPayload {
            auth: Some(HelloAuth {
                token: config.token.clone(),
            }),
            client_id: config.client_id.clone(),
            label: config.label.clone(),
            watch_kinds: config.watch_kinds.clone(),
            presence: config.presence.clone(),
            node: config.node.clone(),
        });
        send_message(&mut socket, &hello, None).await?;
        let welcome = wait_welcome(&mut socket).await?;
        Ok(Self { socket, welcome })
    }

    /// The session id the host assigned; a Voice WS names it.
    pub fn session_id(&self) -> &str {
        &self.welcome.session_id
    }

    /// The host's `welcome` answer.
    pub fn welcome(&self) -> &WelcomePayload {
        &self.welcome
    }

    /// Sends one client frame; `id` is the optional correlation id the host
    /// echoes back. A frame that carries an `id` is answered with a `reply`
    /// frame ([`ServerControlMessage::Reply`]) whose envelope repeats that `id`
    /// and whose
    /// [`ReplyPayload`](ene_protocol::control::ReplyPayload) says whether the
    /// host took the frame; `hello` is answered with `welcome` instead, and a
    /// frame sent without an `id` gets no reply.
    pub async fn send(
        &mut self,
        message: &ClientControlMessage,
        id: Option<String>,
    ) -> Result<(), SdkError> {
        send_message(&mut self.socket, message, id).await
    }

    /// Receives the next host frame with its raw envelope.
    ///
    /// Returns `Ok(None)` once the socket closed. A `ping` is answered with
    /// `pong` before it is handed over; a binary frame is a protocol
    /// violation and comes back as [`SdkError::Protocol`]. A `reply` frame
    /// correlates to the sent frame through the envelope's `id`, and its
    /// [`ReplyPayload`](ene_protocol::control::ReplyPayload) carries `ok`
    /// plus the `error` when the host refused it.
    pub async fn recv(&mut self) -> Result<Option<(RawEnvelope, ServerControlMessage)>, SdkError> {
        match ws::next_frame(&mut self.socket).await? {
            Incoming::Closed => Ok(None),
            Incoming::Binary(_) => Err(SdkError::protocol(
                "unexpected binary frame on the Control WS (docs/api.md section 3 allows JSON text only)",
            )),
            Incoming::Text(text) => {
                let envelope: RawEnvelope =
                    serde_json::from_str(&text).map_err(SdkError::protocol)?;
                let message = ServerControlMessage::from_envelope(envelope.clone())
                    .map_err(SdkError::Protocol)?;
                if matches!(message, ServerControlMessage::Ping) {
                    self.send(&ClientControlMessage::Pong, None).await?;
                }
                Ok(Some((envelope, message)))
            }
        }
    }

    /// Closes the socket with a normal code.
    pub async fn close(self) -> Result<(), SdkError> {
        ws::close(self.socket).await
    }
}

/// Serializes one client message into its envelope and sends it as text.
async fn send_message(
    socket: &mut WebSocket,
    message: &ClientControlMessage,
    id: Option<String>,
) -> Result<(), SdkError> {
    let envelope = message.to_envelope(id).map_err(SdkError::Protocol)?;
    let text = serde_json::to_string(&envelope).map_err(SdkError::protocol)?;
    ws::send_text(socket, text).await
}

/// Reads one frame the host answers to `hello` with: `welcome` is returned,
/// an `error` frame maps to the typed [`SdkError`], and anything else is a
/// protocol violation.
async fn wait_welcome(socket: &mut WebSocket) -> Result<WelcomePayload, SdkError> {
    match ws::next_frame(socket).await? {
        Incoming::Closed => Err(SdkError::protocol(
            "the host closed the socket before `welcome`",
        )),
        Incoming::Binary(_) => Err(SdkError::protocol(
            "unexpected binary frame on the Control WS during handshake",
        )),
        Incoming::Text(text) => {
            let envelope: RawEnvelope = serde_json::from_str(&text).map_err(SdkError::protocol)?;
            match ServerControlMessage::from_envelope(envelope).map_err(SdkError::Protocol)? {
                ServerControlMessage::Welcome(welcome) => check_versions(welcome),
                ServerControlMessage::Error(error) => {
                    Err(SdkError::Protocol(anyhow::Error::new(RemoteError(error))))
                }
                other => Err(SdkError::protocol(format!(
                    "expected `welcome`, got `{other:?}`"
                ))),
            }
        }
    }
}

/// Rejects a `welcome` for a protocol version this SDK cannot speak.
fn check_versions(welcome: WelcomePayload) -> Result<WelcomePayload, SdkError> {
    if welcome.supported_versions.contains(&PROTOCOL_VERSION) {
        Ok(welcome)
    } else {
        Err(SdkError::protocol(format!(
            "the host speaks versions {:?}, this SDK speaks {PROTOCOL_VERSION}",
            welcome.supported_versions
        )))
    }
}
