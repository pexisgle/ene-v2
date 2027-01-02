//! The WebSocket plumbing [`crate::control`] uses: upgrading with an optional
//! Bearer header on a shared or default client, and reading frames while
//! transport-level pings stay below the protocol.

use futures_util::{SinkExt, Stream, StreamExt};
use reqwest_websocket::{Message, Upgrade, WebSocket};
use url::Url;

use crate::http::SdkError;

/// The metadata of one WebSocket close frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WsClose {
    pub code: u16,
    pub reason: String,
}

/// One incoming frame; transport-level pings and pongs never surface here.
pub(crate) enum Incoming {
    Text(String),
    Binary,
    /// The socket closed; the close frame's metadata when the peer sent one.
    Closed(Option<WsClose>),
}

/// Upgrades `path` on `base` to a WebSocket; `http(s)://` becomes `ws(s)://`.
///
/// The `Authorization: Bearer` header is attached only when `bearer_token` is
/// `Some`, so a `None` token upgrades unauthenticated and leaves
/// authentication to the first `hello.auth.token` frame — the shape a
/// browser's WebSocket API can produce (`docs/api.md` section 2-2). A
/// caller-supplied `client` shares its TLS pinning, proxies and timeouts; it
/// must still negotiate HTTP/1.1, because WebSocket upgrades do not exist on
/// HTTP/2. Without one, an HTTP/1-only client is built here.
pub(crate) async fn connect(
    base: &Url,
    path: &str,
    bearer_token: Option<&str>,
    client: Option<reqwest::Client>,
) -> Result<WebSocket, SdkError> {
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
    let client = match client {
        Some(client) => client,
        None => reqwest::Client::builder()
            .http1_only()
            .build()
            .map_err(SdkError::transport)?,
    };
    let request = client.get(url);
    let request = match bearer_token {
        Some(token) => request.bearer_auth(token),
        None => request,
    };
    let response = request
        .upgrade()
        .send()
        .await
        .map_err(SdkError::transport)?;
    response.into_websocket().await.map_err(SdkError::transport)
}

/// Reads the next frame on an unsplit socket, answering transport-level pings
/// with pongs here, never surfacing them.
pub(crate) async fn next_frame(socket: &mut WebSocket) -> Result<Incoming, SdkError> {
    loop {
        match socket.next().await {
            None => return Ok(Incoming::Closed(None)),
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
            Some(Ok(Message::Close { code, reason })) => {
                return Ok(Incoming::Closed(Some(WsClose {
                    code: u16::from(code),
                    reason,
                })));
            }
        }
    }
}

/// Reads the next frame from a split read half, which cannot write.
///
/// A transport-level ping is not answered here: the `tungstenite` transport
/// under `reqwest-websocket` queues the pong automatically and flushes it on
/// the next read or write, on either half of the split. Transport pongs are
/// ignored. A manual pong still goes through
/// [`crate::control::ControlSender::send_pong`].
pub(crate) async fn next_from_stream<S>(stream: &mut S) -> Result<Incoming, SdkError>
where
    S: Stream<Item = Result<Message, reqwest_websocket::Error>> + Unpin,
{
    loop {
        match stream.next().await {
            None => return Ok(Incoming::Closed(None)),
            Some(Err(error)) => return Err(SdkError::transport(error)),
            Some(Ok(Message::Text(text))) => return Ok(Incoming::Text(text)),
            Some(Ok(Message::Binary(_))) => return Ok(Incoming::Binary),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Close { code, reason })) => {
                return Ok(Incoming::Closed(Some(WsClose {
                    code: u16::from(code),
                    reason,
                })));
            }
        }
    }
}
