#![forbid(unsafe_code)]

//! The Voice WS client (`/v1/ws/voice`), per `docs/api.md` section 4.
//!
//! Only a presence with audio opens this socket. Control events travel as
//! JSON text frames in the common envelope; audio travels as binary frames
//! behind the fixed 24-byte [`VoiceBinaryHeader`], so a client can drop the
//! chunks of an interrupted utterance by comparing headers alone.
//!
//! [`VoiceSession::connect`] ties the socket to the Control WS session id,
//! sends the `hello` and waits for `welcome`. [`VoiceSession::recv_frame`]
//! then hands over either a decoded control message or one audio chunk.

use ene_domain::id::ClientId;
use ene_protocol::control::HelloAuth;
use ene_protocol::envelope::{PROTOCOL_VERSION, RawEnvelope};
use ene_protocol::voice::{
    ClientVoiceMessage, ServerVoiceMessage, VoiceBinaryHeader, VoiceHelloPayload,
    VoiceWelcomePayload,
};
use reqwest_websocket::WebSocket;
use url::Url;

use crate::http::{RemoteError, SdkError};
use crate::ws::{self, Incoming};

/// The path of the Voice WS endpoint.
pub const VOICE_WS_PATH: &str = "/v1/ws/voice";

/// One frame received on the Voice WS.
#[derive(Clone, Debug, PartialEq)]
pub enum VoiceFrame {
    /// A JSON control event.
    Control(ServerVoiceMessage),
    /// One audio chunk: the fixed header plus the raw payload bytes.
    Audio {
        /// The 24-byte header every voice binary frame carries.
        header: VoiceBinaryHeader,
        /// The PCM or Opus bytes behind the header.
        payload: Vec<u8>,
    },
}

/// One authenticated Voice WS connection, tied to a Control WS session.
#[derive(Debug)]
pub struct VoiceSession {
    socket: WebSocket,
    welcome: VoiceWelcomePayload,
}

impl VoiceSession {
    /// Connects and ties this socket to the Control WS session `session_id`
    /// (the id [`crate::control::ControlSession::session_id`] returned).
    pub async fn connect(
        base_url: &Url,
        token: &str,
        client_id: &ClientId,
        session_id: &str,
    ) -> Result<Self, SdkError> {
        let mut socket = ws::connect(base_url, VOICE_WS_PATH, token).await?;
        let hello = ClientVoiceMessage::Hello(VoiceHelloPayload {
            auth: Some(HelloAuth {
                token: token.to_owned(),
            }),
            client_id: client_id.clone(),
            session_id: session_id.to_owned(),
        });
        send_message(&mut socket, &hello).await?;
        let welcome = wait_welcome(&mut socket).await?;
        Ok(Self { socket, welcome })
    }

    /// The host's `welcome` answer.
    pub fn welcome(&self) -> &VoiceWelcomePayload {
        &self.welcome
    }

    /// Sends one JSON control frame (`voice.start`, `voice.pause`,
    /// `voice.end`, `ping`, `pong`).
    pub async fn send(&mut self, message: &ClientVoiceMessage) -> Result<(), SdkError> {
        send_message(&mut self.socket, message).await
    }

    /// Sends one audio chunk: the 24-byte header followed by `payload`.
    /// Audio input uses `segment_id` 0.
    pub async fn send_audio(
        &mut self,
        header: &VoiceBinaryHeader,
        payload: &[u8],
    ) -> Result<(), SdkError> {
        ws::send_binary(&mut self.socket, header.encode(payload)).await
    }

    /// Receives the next frame, control or audio.
    ///
    /// Returns `Ok(None)` once the socket closed. A `ping` control message is
    /// answered with `pong` before it is handed over.
    pub async fn recv_frame(&mut self) -> Result<Option<VoiceFrame>, SdkError> {
        match ws::next_frame(&mut self.socket).await? {
            Incoming::Closed => Ok(None),
            Incoming::Text(text) => {
                let envelope: RawEnvelope =
                    serde_json::from_str(&text).map_err(SdkError::protocol)?;
                let message =
                    ServerVoiceMessage::from_envelope(envelope).map_err(SdkError::Protocol)?;
                if matches!(message, ServerVoiceMessage::Ping) {
                    self.send(&ClientVoiceMessage::Pong).await?;
                }
                Ok(Some(VoiceFrame::Control(message)))
            }
            Incoming::Binary(bytes) => {
                let (header, payload) =
                    VoiceBinaryHeader::decode(&bytes).map_err(SdkError::Protocol)?;
                Ok(Some(VoiceFrame::Audio {
                    header,
                    payload: payload.to_vec(),
                }))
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
    message: &ClientVoiceMessage,
) -> Result<(), SdkError> {
    let envelope = message
        .to_envelope(None, None)
        .map_err(SdkError::Protocol)?;
    let text = serde_json::to_string(&envelope).map_err(SdkError::protocol)?;
    ws::send_text(socket, text).await
}

/// Reads one frame the host answers to `hello` with: `welcome` is returned,
/// an `error` frame maps to the typed [`SdkError`], and anything else is a
/// protocol violation.
async fn wait_welcome(socket: &mut WebSocket) -> Result<VoiceWelcomePayload, SdkError> {
    match ws::next_frame(socket).await? {
        Incoming::Closed => Err(SdkError::protocol(
            "the host closed the socket before `welcome`",
        )),
        Incoming::Binary(_) => Err(SdkError::protocol(
            "unexpected binary frame on the Voice WS during handshake",
        )),
        Incoming::Text(text) => {
            let envelope: RawEnvelope = serde_json::from_str(&text).map_err(SdkError::protocol)?;
            match ServerVoiceMessage::from_envelope(envelope).map_err(SdkError::Protocol)? {
                ServerVoiceMessage::Welcome(welcome) => check_versions(welcome),
                ServerVoiceMessage::Error(error) => {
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
fn check_versions(welcome: VoiceWelcomePayload) -> Result<VoiceWelcomePayload, SdkError> {
    if welcome.supported_versions.contains(&PROTOCOL_VERSION) {
        Ok(welcome)
    } else {
        Err(SdkError::protocol(format!(
            "the host speaks versions {:?}, this SDK speaks {PROTOCOL_VERSION}",
            welcome.supported_versions
        )))
    }
}
