//! Official `ene-host` binary: thin HTTP + WebSocket transport wiring around
//! `ene-host-kernel` and the built-in Host plugins.
//!
//! - [`auth`]: device tokens, pairing applications and the `Host` / `Origin` /
//!   CORS guard of `docs/api.md` 2.
//! - [`blobs`]: the short-lived blob store and the content-addressed avatars.
//! - [`config`]: unified `AppConfig` loader via `figment`
//!   (`Default < config.json < ENE_* env < CLI flags`).
//! - [`http`]: every `/v1/*` route of `docs/api.md` 5.
//! - [`paths`]: default directory layout, discovery file and bundled asset lookup.
//! - [`server`]: [`HostServer::start`](server::HostServer::start), the one call
//!   that opens the store, wires the kernel and starts listening.
//! - [`state`]: what the transport remembers besides the kernel.
//! - [`ws`]: the Control WS (`docs/api.md` 3).
//!
//! The crate holds no dialogue logic of its own: it translates between the
//! wire types of `ene-protocol` and the typed kernel commands, and keeps the
//! role table of `docs/api.md` 2-1 in exactly one place.

pub mod auth;
pub mod blobs;
pub mod config;
pub mod error;
pub mod http;
pub mod paths;
pub mod server;
pub mod state;
pub mod ws;

pub use auth::{AuthPrincipal, AuthStore, HostGuard, IssuedToken};
pub use error::{ApiError, ApiResult};
pub use server::{HostConfig, HostServer, RunningHost};
pub use state::HostState;
