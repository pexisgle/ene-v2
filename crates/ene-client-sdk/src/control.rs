//! The Control WS client (`/v1/ws/control`), per `docs/api.md` section 3:
//! `hello`/`welcome` auth, then JSON text frames only — `ping` is answered
//! with `pong`, a binary frame is a protocol violation, a reconnect is a fresh
//! [`ControlSession::connect`].
//!
//! Besides the plain [`ControlSession`], the module offers typed close
//! metadata ([`ControlClose`]), typed events ([`ControlEvent`]), correlation-id
//! requests ([`ControlSession::request`]) and a [`ControlSession::split`] into
//! a [`ControlSender`] and a [`ControlReceiver`] for concurrent use.

use ene_domain::id::ClientId;
use ene_protocol::control::{
    ClientControlFrame, ClientControlMessage, HelloAuth, HelloPayload, NodeCaps, PresenceCaps,
    ReplyPayload, ServerControlFrame, ServerControlMessage, WelcomePayload,
};
use ene_protocol::envelope::{ControlCloseCode, PROTOCOL_VERSION, RawEnvelope, SUPPORTED_VERSIONS};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{Sink, SinkExt, StreamExt};
use reqwest_websocket::{CloseCode, Message, WebSocket};
use url::Url;

use crate::http::{RemoteError, SdkError};
use crate::ws::{self, Incoming};

pub const CONTROL_WS_PATH: &str = "/v1/ws/control";

/// The `reqwest-websocket` error every sink and stream here shares.
type WsError = reqwest_websocket::Error;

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

/// Where the device token authenticates a Control WS connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ControlAuthMode {
    /// As the upgrade's `Authorization: Bearer` header and again as
    /// `hello.auth.token`.
    #[default]
    HeaderAndHello,
    /// Only as `hello.auth.token`: the HTTP upgrade carries no `Authorization`
    /// header, the shape a browser's WebSocket API produces (`docs/api.md`
    /// section 2-2).
    HelloOnly,
}

/// The transport and auth choices [`ControlSession::connect_with_options`] takes.
#[derive(Clone, Debug, Default)]
pub struct ControlConnectOptions {
    /// A caller-supplied `reqwest` client, sharing its TLS pinning, proxies and
    /// timeouts. It must still negotiate HTTP/1.1: WebSocket upgrades do not
    /// exist on HTTP/2. `None` builds an HTTP/1-only client.
    pub client: Option<reqwest::Client>,
    /// Where the device token authenticates the connection.
    pub auth_mode: ControlAuthMode,
}

impl ControlConnectOptions {
    /// Shares a caller-supplied `reqwest` client for the upgrade.
    pub fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = Some(client);
        self
    }

    /// Chooses where the device token authenticates the connection.
    pub fn with_auth_mode(mut self, auth_mode: ControlAuthMode) -> Self {
        self.auth_mode = auth_mode;
        self
    }
}

/// The typed metadata of a Control WS close.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlClose {
    /// The numeric close code on the wire.
    pub code: u16,
    /// The documented code it names, when it is one of `docs/api.md` section
    /// 3-1's.
    pub known: Option<ControlCloseCode>,
    pub reason: String,
}

impl ControlClose {
    /// The close a raw code and reason describe, resolving the documented code.
    pub fn from_raw(code: u16, reason: String) -> Self {
        Self {
            code,
            known: ControlCloseCode::from_code(code),
            reason,
        }
    }

    /// Whether a client should reconnect automatically after this close: the
    /// documented code decides, an undocumented code reconnects, and a normal
    /// close (1000) never does.
    pub fn should_reconnect(&self) -> bool {
        match self.known {
            Some(code) => code.should_reconnect(),
            None => self.code != 1000,
        }
    }
}

/// One typed event off the Control WS.
#[derive(Clone, Debug, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "the frame variant carries the decoded envelope and message inline, which is the typed API callers match on; boxing would only move the size behind a pointer"
)]
pub enum ControlEvent {
    /// One host frame, with its raw envelope and decoded message.
    Frame {
        envelope: RawEnvelope,
        message: ServerControlMessage,
    },
    /// The socket closed; the close frame's metadata when the host sent one.
    Closed(Option<ControlClose>),
}

impl ControlEvent {
    /// The typed frame this event carries, or `None` once the socket closed.
    pub fn into_server_frame(self) -> Option<ServerControlFrame> {
        match self {
            Self::Frame { envelope, message } => Some(ServerControlFrame {
                v: envelope.v,
                id: envelope.id,
                message,
            }),
            Self::Closed(_) => None,
        }
    }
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
        Self::connect_with_options(config, &ControlConnectOptions::default()).await
    }

    /// Connects with explicit transport and auth [`ControlConnectOptions`].
    pub async fn connect_with_options(
        config: &ControlConfig,
        options: &ControlConnectOptions,
    ) -> Result<Self, SdkError> {
        let bearer = match options.auth_mode {
            ControlAuthMode::HeaderAndHello => Some(config.token.as_str()),
            ControlAuthMode::HelloOnly => None,
        };
        let mut socket = ws::connect(
            &config.base_url,
            CONTROL_WS_PATH,
            bearer,
            options.client.clone(),
        )
        .await?;
        let token = config.token.clone();
        let hello = ClientControlMessage::Hello(HelloPayload {
            auth: Some(HelloAuth { token }),
            client_id: config.client_id.clone(),
            label: config.label.clone(),
            presence: config.presence.clone(),
            node: config.node.clone(),
        });
        write_message(&mut socket, &hello, None).await?;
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
        write_message(&mut self.socket, message, id).await
    }

    /// Sends one full client frame, validating its protocol version first.
    pub async fn send_frame(&mut self, frame: &ClientControlFrame) -> Result<(), SdkError> {
        write_frame(&mut self.socket, frame).await
    }

    /// Sends `message` with a fresh UUIDv7 correlation id and returns the id.
    pub async fn send_request(
        &mut self,
        message: &ClientControlMessage,
    ) -> Result<String, SdkError> {
        write_request(&mut self.socket, message).await
    }

    /// Sends `message` with a fresh correlation id and waits for the matching
    /// `reply`, buffering the host frames that arrive in between.
    ///
    /// Returns the matching [`ReplyPayload`] and the buffered frames in
    /// arrival order. A close before the matching reply is a protocol error.
    pub async fn request(
        &mut self,
        message: &ClientControlMessage,
    ) -> Result<(ReplyPayload, Vec<ServerControlFrame>), SdkError> {
        let id = self.send_request(message).await?;
        let mut buffered = Vec::new();
        loop {
            match self.recv_event().await? {
                ControlEvent::Frame { envelope, message } => {
                    let matched = envelope.id.as_deref() == Some(id.as_str());
                    match (matched, message) {
                        (true, ServerControlMessage::Reply(reply)) => {
                            return Ok((reply, buffered));
                        }
                        (_, message) => buffered.push(ServerControlFrame {
                            v: envelope.v,
                            id: envelope.id,
                            message,
                        }),
                    }
                }
                ControlEvent::Closed(close) => {
                    return Err(SdkError::protocol(format!(
                        "the socket closed before the reply to `{id}` (close: {close:?})"
                    )));
                }
            }
        }
    }

    /// Receives the next host frame with its raw envelope, or `Ok(None)` once closed.
    /// A `ping` is answered with `pong` first.
    pub async fn recv(&mut self) -> Result<Option<(RawEnvelope, ServerControlMessage)>, SdkError> {
        match self.recv_event().await? {
            ControlEvent::Frame { envelope, message } => Ok(Some((envelope, message))),
            ControlEvent::Closed(_) => Ok(None),
        }
    }

    /// Receives the next typed event; an in-band `ping` is answered with
    /// `pong` first, as [`ControlSession::recv`] does.
    pub async fn recv_event(&mut self) -> Result<ControlEvent, SdkError> {
        let event = event_from_incoming(ws::next_frame(&mut self.socket).await?)?;
        if let ControlEvent::Frame {
            message: ServerControlMessage::Ping,
            ..
        } = &event
        {
            self.send(&ClientControlMessage::Pong, None).await?;
        }
        Ok(event)
    }

    /// Receives the next host frame as a typed [`ServerControlFrame`], or
    /// `Ok(None)` once the socket closed.
    pub async fn recv_frame(&mut self) -> Result<Option<ServerControlFrame>, SdkError> {
        Ok(self.recv_event().await?.into_server_frame())
    }

    /// Splits the connection into a sending and a receiving half, so one task
    /// can send while another receives. Both halves keep the [`WelcomePayload`].
    pub fn split(self) -> (ControlSender, ControlReceiver) {
        let Self { socket, welcome } = self;
        let (sink, stream) = socket.split();
        (
            ControlSender {
                sink,
                welcome: welcome.clone(),
            },
            ControlReceiver { stream, welcome },
        )
    }

    pub async fn close(self) -> Result<(), SdkError> {
        let result = self.socket.close(CloseCode::Normal, None).await;
        result.map_err(SdkError::transport)
    }
}

/// The sending half of a split [`ControlSession`].
#[derive(Debug)]
pub struct ControlSender {
    sink: SplitSink<WebSocket, Message>,
    welcome: WelcomePayload,
}

impl ControlSender {
    pub fn welcome(&self) -> &WelcomePayload {
        &self.welcome
    }

    pub fn session_id(&self) -> &str {
        &self.welcome.session_id
    }

    /// Sends one client frame; `id` is the correlation id the host echoes in its `reply`.
    pub async fn send(
        &mut self,
        message: &ClientControlMessage,
        id: Option<String>,
    ) -> Result<(), SdkError> {
        write_message(&mut self.sink, message, id).await
    }

    /// Sends one full client frame, validating its protocol version first.
    pub async fn send_frame(&mut self, frame: &ClientControlFrame) -> Result<(), SdkError> {
        write_frame(&mut self.sink, frame).await
    }

    /// Sends `message` with a fresh UUIDv7 correlation id and returns the id.
    pub async fn send_request(
        &mut self,
        message: &ClientControlMessage,
    ) -> Result<String, SdkError> {
        write_request(&mut self.sink, message).await
    }

    /// Sends a transport-level pong, for answering a ping by hand; the
    /// transport otherwise answers pings automatically.
    pub async fn send_pong(&mut self, payload: Vec<u8>) -> Result<(), SdkError> {
        self.sink
            .send(Message::Pong(payload.into()))
            .await
            .map_err(SdkError::transport)
    }

    /// Sends a normal (1000) close frame; the transport finishes closing once
    /// both halves are dropped.
    pub async fn close(&mut self) -> Result<(), SdkError> {
        self.sink
            .send(Message::Close {
                code: CloseCode::Normal,
                reason: String::new(),
            })
            .await
            .map_err(SdkError::transport)
    }
}

/// The receiving half of a split [`ControlSession`].
///
/// Transport-level pings never surface here: the `tungstenite` transport
/// answers them automatically, flushed on the next read or write on either
/// half (a manual pong goes through [`ControlSender::send_pong`]). Unlike
/// [`ControlSession::recv_event`], an in-band `ping` frame is returned
/// unanswered — answer it with [`ControlSender::send`]`(ClientControlMessage::Pong)`.
#[derive(Debug)]
pub struct ControlReceiver {
    stream: SplitStream<WebSocket>,
    welcome: WelcomePayload,
}

impl ControlReceiver {
    pub fn welcome(&self) -> &WelcomePayload {
        &self.welcome
    }

    pub fn session_id(&self) -> &str {
        &self.welcome.session_id
    }

    /// Receives the next typed event off the read half.
    pub async fn recv_event(&mut self) -> Result<ControlEvent, SdkError> {
        event_from_incoming(ws::next_from_stream(&mut self.stream).await?)
    }

    /// Receives the next host frame as a typed [`ServerControlFrame`], or
    /// `Ok(None)` once the socket closed.
    pub async fn recv_frame(&mut self) -> Result<Option<ServerControlFrame>, SdkError> {
        Ok(self.recv_event().await?.into_server_frame())
    }
}

/// Sends one client message as its envelope JSON text frame.
async fn write_message<S>(
    sink: &mut S,
    message: &ClientControlMessage,
    id: Option<String>,
) -> Result<(), SdkError>
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    let envelope = message.to_envelope(id).map_err(SdkError::Protocol)?;
    write_envelope(sink, &envelope).await
}

/// Sends one raw envelope as a JSON text frame.
async fn write_envelope<S>(sink: &mut S, envelope: &RawEnvelope) -> Result<(), SdkError>
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    let text = serde_json::to_string(envelope).map_err(SdkError::protocol)?;
    sink.send(Message::Text(text))
        .await
        .map_err(SdkError::transport)
}

/// Sends one full client frame, rejecting a version this SDK cannot speak.
async fn write_frame<S>(sink: &mut S, frame: &ClientControlFrame) -> Result<(), SdkError>
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    if !SUPPORTED_VERSIONS.contains(&frame.v) {
        return Err(SdkError::protocol(format!(
            "cannot send a frame at version {}, this SDK speaks {SUPPORTED_VERSIONS:?}",
            frame.v
        )));
    }
    let text = serde_json::to_string(frame).map_err(SdkError::protocol)?;
    sink.send(Message::Text(text))
        .await
        .map_err(SdkError::transport)
}

/// Sends `message` with a fresh UUIDv7 correlation id and returns the id.
async fn write_request<S>(sink: &mut S, message: &ClientControlMessage) -> Result<String, SdkError>
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    let id = uuid::Uuid::now_v7().to_string();
    write_message(sink, message, Some(id.clone())).await?;
    Ok(id)
}

/// Decodes one incoming transport frame into a typed event.
fn event_from_incoming(incoming: Incoming) -> Result<ControlEvent, SdkError> {
    match incoming {
        Incoming::Text(text) => {
            let (envelope, message) = decode_frame(&text)?;
            Ok(ControlEvent::Frame { envelope, message })
        }
        Incoming::Binary => Err(SdkError::protocol("unexpected binary frame")),
        Incoming::Closed(close) => {
            Ok(ControlEvent::Closed(close.map(|close| {
                ControlClose::from_raw(close.code, close.reason)
            })))
        }
    }
}

fn decode_frame(text: &str) -> Result<(RawEnvelope, ServerControlMessage), SdkError> {
    let envelope: RawEnvelope = serde_json::from_str(text).map_err(SdkError::protocol)?;
    let decoded = ServerControlMessage::from_envelope(envelope.clone());
    Ok((envelope, decoded.map_err(SdkError::Protocol)?))
}

/// Reads the frame the host answers to `hello` with: `welcome` is returned, an `error`
/// frame maps to the typed [`SdkError`], anything else violates.
async fn wait_welcome(socket: &mut WebSocket) -> Result<WelcomePayload, SdkError> {
    match ws::next_frame(socket).await? {
        Incoming::Closed(_) => Err(SdkError::protocol("socket closed before `welcome`")),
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
