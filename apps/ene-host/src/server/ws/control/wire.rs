//! The frame-level reading and writing the Control WS handshake and session
//! share: one envelope off the socket, one message onto it.

use super::handshake::Refusal;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use ene_domain::types::ErrorReason;
use ene_protocol::control::{ErrorPayload, ServerControlMessage};
use ene_protocol::envelope::{
    CLOSE_MESSAGE_TOO_BIG, CLOSE_TIMEOUT, CLOSE_UNAUTHORIZED, MAX_CONTROL_FRAME_BYTES, RawEnvelope,
};
use std::time::Duration;

/// Reads one envelope from the socket, skipping transport-level keepalives.
///
/// One deadline covers the whole wait, so a stream of Ping or Pong frames
/// cannot stretch the handshake; and a frame over the Control WS bound is
/// refused before it is parsed.
pub(super) async fn next_envelope(
    socket: &mut WebSocket,
    within: Duration,
) -> Result<RawEnvelope, Refusal> {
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

/// One message as the text the socket carries.
pub(super) fn text_of(message: &ServerControlMessage, id: Option<String>) -> Option<String> {
    let envelope = message.to_envelope(id).ok()?;
    serde_json::to_string(&envelope).ok()
}

/// One close frame with its code.
pub(super) fn close_frame(code: u16, reason: &'static str) -> Message {
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }))
}

/// Writes one frame, treating a closed socket as the end of the conversation.
pub(super) async fn write(socket: &mut WebSocket, message: Message) -> bool {
    if socket.send(message).await.is_err() {
        tracing::debug!("a WebSocket frame could not be sent");
        return false;
    }
    true
}

/// A refusal as the typed payload both the `error` frame and a `reply` carry.
pub(super) fn error_payload(reason: ErrorReason, message: impl Into<String>) -> ErrorPayload {
    ErrorPayload {
        reason,
        message: message.into(),
        field: None,
        supported_versions: None,
    }
}
