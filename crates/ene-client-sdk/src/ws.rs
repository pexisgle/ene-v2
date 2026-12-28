#![forbid(unsafe_code)]

//! The WebSocket plumbing [`crate::control`] and [`crate::voice`] share:
//! deriving a `ws(s)://` URL from the HTTP base URL, upgrading with the
//! Bearer header, and reading frames while answering transport-level pings.
//!
//! Both sockets authenticate the same way (`docs/api.md` section 2-2): the
//! upgrade request carries `Authorization: Bearer <token>`, and the first
//! in-band `hello` repeats the token in `auth` for hosts that did not
//! authenticate the upgrade.

use futures_util::{SinkExt, StreamExt};
use reqwest_websocket::{CloseCode, Message, Upgrade, WebSocket};
use url::Url;

use crate::http::SdkError;

/// One incoming WebSocket frame, with transport-level ping/pong already
/// handled: pings are answered with pongs here and never surface.
#[derive(Debug)]
pub(crate) enum Incoming {
    /// A UTF-8 JSON text frame.
    Text(String),
    /// A binary frame.
    Binary(Vec<u8>),
    /// The peer closed the socket, or the stream ended.
    Closed,
}

/// Derives the WebSocket URL for `path` from an HTTP(S) base URL:
/// `http://` becomes `ws://`, `https://` becomes `wss://`.
pub(crate) fn ws_url(base: &Url, path: &str) -> Result<Url, SdkError> {
    let mut url = base.clone();
    let scheme = match url.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        other => {
            return Err(SdkError::protocol(format!(
                "cannot derive a WebSocket URL from the `{other}` scheme"
            )));
        }
    };
    url.set_scheme(scheme)
        .map_err(|()| SdkError::protocol(format!("cannot set the `{scheme}` scheme")))?;
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// Upgrades `path` on `base` to a WebSocket, sending the Bearer token on the
/// upgrade request. The client is HTTP/1 only: WebSocket upgrades do not
/// exist on HTTP/2.
pub(crate) async fn connect(base: &Url, path: &str, token: &str) -> Result<WebSocket, SdkError> {
    let url = ws_url(base, path)?;
    let client = reqwest::Client::builder()
        .http1_only()
        .build()
        .map_err(SdkError::transport)?;
    let response = client
        .get(url)
        .bearer_auth(token)
        .upgrade()
        .send()
        .await
        .map_err(SdkError::transport)?;
    response.into_websocket().await.map_err(SdkError::transport)
}

/// Sends one JSON text frame.
pub(crate) async fn send_text(socket: &mut WebSocket, text: String) -> Result<(), SdkError> {
    socket
        .send(Message::Text(text))
        .await
        .map_err(SdkError::transport)
}

/// Sends one binary frame.
pub(crate) async fn send_binary(socket: &mut WebSocket, bytes: Vec<u8>) -> Result<(), SdkError> {
    socket
        .send(Message::Binary(bytes.into()))
        .await
        .map_err(SdkError::transport)
}

/// Reads the next frame, answering transport-level pings with pongs and
/// skipping transport-level pongs.
pub(crate) async fn next_frame(socket: &mut WebSocket) -> Result<Incoming, SdkError> {
    loop {
        let message = socket.next().await;
        match message {
            None => return Ok(Incoming::Closed),
            Some(Err(error)) => return Err(SdkError::transport(error)),
            Some(Ok(Message::Text(text))) => return Ok(Incoming::Text(text)),
            Some(Ok(Message::Binary(bytes))) => return Ok(Incoming::Binary(bytes.to_vec())),
            Some(Ok(Message::Ping(payload))) => {
                socket
                    .send(Message::Pong(payload))
                    .await
                    .map_err(SdkError::transport)?;
            }
            Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Close { .. })) => return Ok(Incoming::Closed),
        }
    }
}

/// Closes the socket with a normal code.
pub(crate) async fn close(socket: WebSocket) -> Result<(), SdkError> {
    socket
        .close(CloseCode::Normal, None)
        .await
        .map_err(SdkError::transport)
}
