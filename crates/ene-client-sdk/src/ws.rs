#![forbid(unsafe_code)]

//! The WebSocket plumbing [`crate::control`] uses: upgrading with the Bearer
//! header, and reading frames while answering transport-level pings.

use futures_util::{SinkExt, StreamExt};
use reqwest_websocket::{Message, Upgrade, WebSocket};
use url::Url;

use crate::http::SdkError;

/// One incoming frame; transport-level pings are answered with pongs here, never surfaced.
pub(crate) enum Incoming {
    Text(String),
    Binary,
    Closed,
}

/// Upgrades `path` on `base` to a WebSocket with the Bearer token; `http(s)://` becomes
/// `ws(s)://`. The client is HTTP/1 only: WebSocket upgrades do not exist on HTTP/2.
pub(crate) async fn connect(base: &Url, path: &str, token: &str) -> Result<WebSocket, SdkError> {
    let mut url = base.clone();
    let scheme = match url.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        other => {
            let message = format!("cannot derive a WebSocket URL from the `{other}` scheme");
            return Err(SdkError::protocol(message));
        }
    };
    url.set_scheme(scheme)
        .map_err(|()| SdkError::protocol(format!("cannot set the `{scheme}` scheme")))?;
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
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

/// Reads the next frame, answering transport-level pings with pongs.
pub(crate) async fn next_frame(socket: &mut WebSocket) -> Result<Incoming, SdkError> {
    loop {
        match socket.next().await {
            None => return Ok(Incoming::Closed),
            Some(Err(error)) => return Err(SdkError::transport(error)),
            Some(Ok(Message::Text(text))) => return Ok(Incoming::Text(text)),
            Some(Ok(Message::Binary(_))) => return Ok(Incoming::Binary),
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
