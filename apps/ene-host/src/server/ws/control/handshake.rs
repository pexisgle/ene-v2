//! The handshake of the Control WS: the bounded wait for the first `hello`,
//! the authentication of the device behind it, and the refusal of everything
//! that may not become a session.

use super::wire::{close_frame, next_envelope, text_of, write};
use crate::server::auth::AuthPrincipal;
use crate::server::state::{HostState, MAX_PENDING_HANDSHAKES};
use axum::extract::ws::{Message, WebSocket};
use ene_domain::types::{BodyCatalog, ClientRole, ErrorReason};
use ene_host_kernel::ClientHello;
use ene_protocol::control::{
    ClientControlMessage, ErrorPayload, HelloPayload, PresenceCaps, ServerControlMessage,
};
use ene_protocol::envelope::{
    CLOSE_FORBIDDEN, CLOSE_STATE_UNAVAILABLE, CLOSE_UNAUTHORIZED, CLOSE_UNSUPPORTED_VERSION,
    SUPPORTED_VERSIONS,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;

/// How long a client has to send its `hello` after the upgrade.
const HELLO_TIMEOUT: Duration = Duration::from_secs(3);

/// Why a connection was refused before it became a session.
#[derive(Debug)]
pub(super) struct Refusal {
    /// The WebSocket close code this refusal closes with.
    code: u16,
    /// The typed reason the `error` frame carries.
    pub(super) reason: ErrorReason,
    /// One sentence for the log and the developer.
    pub(super) message: String,
}

impl Refusal {
    pub(super) fn of(code: u16, reason: ErrorReason, message: impl Into<String>) -> Self {
        Self {
            code,
            reason,
            message: message.into(),
        }
    }

    /// The refusal of a state this host could not read: the client is told, and
    /// the socket closes with `1011` so it reconnects instead of showing an
    /// empty world.
    pub(super) fn unreadable(error: impl std::fmt::Display) -> Self {
        Self::of(
            CLOSE_STATE_UNAVAILABLE,
            ErrorReason::Internal,
            error.to_string(),
        )
    }
}

/// Reads and checks the first frame of a Control WS connection.
pub(super) async fn read_hello(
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
pub(super) fn declared_roles(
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
pub(super) fn body_of(presence: Option<PresenceCaps>) -> Option<BodyCatalog> {
    presence.map(|caps| caps.body.unwrap_or_default())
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
                MAX_PENDING_HANDSHAKES
            ),
        )
    })
}

/// Logs one refusal and closes the socket with the typed `error` frame.
pub(super) async fn refuse(mut socket: WebSocket, refusal: Refusal) {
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
