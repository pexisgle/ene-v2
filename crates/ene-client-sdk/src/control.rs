#![forbid(unsafe_code)]

//! The Control WS client (`/v1/ws/control`), per `docs/api.md` section 3:
//! `hello`/`welcome` auth, then JSON text frames only — `ping` is answered
//! with `pong`, a binary frame is a protocol violation, a reconnect is a fresh
//! [`ControlSession::connect`].

use ene_domain::id::ClientId;
use ene_protocol::control::{
    ClientControlMessage, HelloAuth, HelloPayload, NodeCaps, PresenceCaps, ServerControlMessage,
    WelcomePayload,
};
use ene_protocol::envelope::{PROTOCOL_VERSION, RawEnvelope};
use futures_util::SinkExt;
use reqwest_websocket::{CloseCode, Message, WebSocket};
use url::Url;

use crate::http::{RemoteError, SdkError};
use crate::ws::{self, Incoming};

pub const CONTROL_WS_PATH: &str = "/v1/ws/control";

/// Everything one Control WS connection declares about itself.
#[derive(Clone, Debug)]
pub struct ControlConfig {
    pub base_url: Url,
    /// The device token, sent as the upgrade Bearer header and as `hello.auth`.
    pub token: String,
    pub client_id: ClientId,
    pub label: String,
    pub presence: Option<PresenceCaps>,
    pub node: Option<NodeCaps>,
}

/// One authenticated Control WS connection.
#[derive(Debug)]
pub struct ControlSession {
    socket: WebSocket,
    welcome: WelcomePayload,
}

impl ControlSession {
    /// Connects and declares the config's roles; a reconnect uses this too.
    pub async fn connect(config: &ControlConfig) -> Result<Self, SdkError> {
        let mut socket = ws::connect(&config.base_url, CONTROL_WS_PATH, &config.token).await?;
        let token = config.token.clone();
        let hello = ClientControlMessage::Hello(HelloPayload {
            auth: Some(HelloAuth { token }),
            client_id: config.client_id.clone(),
            label: config.label.clone(),
            presence: config.presence.clone(),
            node: config.node.clone(),
        });
        send_message(&mut socket, &hello, None).await?;
        let welcome = wait_welcome(&mut socket).await?;
        Ok(Self { socket, welcome })
    }

    pub fn session_id(&self) -> &str {
        &self.welcome.session_id
    }

    pub fn welcome(&self) -> &WelcomePayload {
        &self.welcome
    }

    /// Sends one client frame; `id` is the correlation id the host echoes in its `reply`.
    pub async fn send(
        &mut self,
        message: &ClientControlMessage,
        id: Option<String>,
    ) -> Result<(), SdkError> {
        send_message(&mut self.socket, message, id).await
    }

    /// Receives the next host frame with its raw envelope, or `Ok(None)` once closed.
    /// A `ping` is answered with `pong` first.
    pub async fn recv(&mut self) -> Result<Option<(RawEnvelope, ServerControlMessage)>, SdkError> {
        match ws::next_frame(&mut self.socket).await? {
            Incoming::Closed => Ok(None),
            Incoming::Binary => Err(SdkError::protocol("unexpected binary frame")),
            Incoming::Text(text) => {
                let (envelope, message) = decode_frame(&text)?;
                if matches!(message, ServerControlMessage::Ping) {
                    self.send(&ClientControlMessage::Pong, None).await?;
                }
                Ok(Some((envelope, message)))
            }
        }
    }

    pub async fn close(self) -> Result<(), SdkError> {
        let result = self.socket.close(CloseCode::Normal, None).await;
        result.map_err(SdkError::transport)
    }
}

fn decode_frame(text: &str) -> Result<(RawEnvelope, ServerControlMessage), SdkError> {
    let envelope: RawEnvelope = serde_json::from_str(text).map_err(SdkError::protocol)?;
    let decoded = ServerControlMessage::from_envelope(envelope.clone());
    Ok((envelope, decoded.map_err(SdkError::Protocol)?))
}

async fn send_message(
    socket: &mut WebSocket,
    message: &ClientControlMessage,
    id: Option<String>,
) -> Result<(), SdkError> {
    let envelope = message.to_envelope(id).map_err(SdkError::Protocol)?;
    let text = serde_json::to_string(&envelope).map_err(SdkError::protocol)?;
    let frame = Message::Text(text);
    socket.send(frame).await.map_err(SdkError::transport)
}

/// Reads the frame the host answers to `hello` with: `welcome` is returned, an `error`
/// frame maps to the typed [`SdkError`], anything else violates.
async fn wait_welcome(socket: &mut WebSocket) -> Result<WelcomePayload, SdkError> {
    match ws::next_frame(socket).await? {
        Incoming::Closed => Err(SdkError::protocol("socket closed before `welcome`")),
        Incoming::Binary => Err(SdkError::protocol("unexpected binary frame in handshake")),
        Incoming::Text(text) => match decode_frame(&text)?.1 {
            ServerControlMessage::Welcome(welcome) => check_versions(welcome),
            ServerControlMessage::Error(error) => {
                Err(SdkError::Protocol(anyhow::Error::new(RemoteError(error))))
            }
            other => Err(SdkError::protocol(format!(
                "expected `welcome`, got `{other:?}`"
            ))),
        },
    }
}

/// Rejects a `welcome` for a protocol version this SDK cannot speak.
fn check_versions(welcome: WelcomePayload) -> Result<WelcomePayload, SdkError> {
    if welcome.supported_versions.contains(&PROTOCOL_VERSION) {
        return Ok(welcome);
    }
    Err(SdkError::protocol(format!(
        "the host speaks versions {:?}, this SDK speaks {PROTOCOL_VERSION}",
        welcome.supported_versions
    )))
}
