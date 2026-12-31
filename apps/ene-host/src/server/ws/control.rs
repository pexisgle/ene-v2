//! The Control WS (`/v1/ws/control`), per `docs/api.md` section 3.
//!
//! The socket authenticates itself: the `Authorization: Bearer` header of the
//! upgrade, or `hello.auth.token` inside three seconds. It then declares its
//! roles, receives `welcome` with a session id of its own, and from then on
//! carries JSON only — a binary frame is a protocol violation. Every connection
//! starts from one snapshot and is told only what happens after it. What the
//! person does is sent over HTTP; the socket carries what only a connection can
//! (`hello`, `client.update`, `node.event` and the keepalive).
//!
//! The parts live in the submodules beside this file: [`handshake`] reads and
//! checks the `hello` and refuses what may not become a session, [`session`]
//! runs one accepted connection from its snapshot to its departure, and
//! [`wire`] holds the frame-level reading and writing both share.

mod handshake;
mod session;
mod wire;

use crate::server::state::HostState;
use axum::{
    extract::{
        State,
        ws::{WebSocket, WebSocketUpgrade},
    },
    http::HeaderMap,
    response::Response,
};
use session::{Departure, Session};
use std::sync::Arc;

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

/// Reads the `hello`, authenticates the device, answers `welcome` and syncs.
async fn serve_control(state: Arc<HostState>, mut socket: WebSocket, bearer: Option<String>) {
    let (principal, hello) =
        match handshake::read_hello(&mut socket, &state, bearer.as_deref()).await {
            Ok(declaration) => declaration,
            Err(refusal) => {
                handshake::refuse(socket, refusal).await;
                return;
            }
        };
    let mut session = Session::new(state, socket, principal, hello);
    if let Err(refusal) = session.start().await {
        // The declaration already reached the kernel, so a connection that
        // never started leaves the same way a closed one does.
        session.depart_and_refuse(refusal).await;
        return;
    }
    match session.run().await {
        // A replaced session says nothing on the way out: the newer connection
        // of the same device has already taken its place.
        Departure::Replaced => {}
        Departure::Closed => session.depart().await,
    }
}
