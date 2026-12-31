//! Official `ene-host` binary: thin HTTP + WebSocket transport wiring around
//! `ene-host-kernel` and the built-in Host plugins.
//!
//! - [`config`]: unified `AppConfig` loader via `figment`
//!   (`Default < config.json < ENE_* env < CLI flags`).
//! - [`paths`]: default directory layout, discovery file and bundled asset lookup.
//! - [`server`]: the whole transport surface. [`HostServer::start`](server::HostServer::start)
//!   is the one call that opens the store, wires the kernel and starts
//!   listening; beside it [`server::auth`] holds the device tokens, the one-time
//!   pairing invites and the `Host` / `Origin` / CORS guard of `docs/api.md` 2,
//!   [`server::blobs`] the short-lived blob store and the content-addressed
//!   avatars, [`server::http`] serves every `/v1/*` route of `docs/api.md` 5,
//!   [`server::ws`] the WebSocket endpoints (the Control WS of `docs/api.md` 3
//!   today), [`server::state`] what the transport remembers besides the kernel,
//!   and [`server::error`] the typed refusal both transports share.
//!
//! The crate holds no dialogue logic of its own: it translates between the
//! wire types of `ene-protocol` and the typed kernel commands, and keeps the
//! role table of `docs/api.md` 2-1 in exactly one place.

pub mod config;
pub mod paths;
pub mod server;

pub use server::auth::{AuthPrincipal, AuthStore, HostGuard, IssuedToken};
pub use server::blobs::{AvatarStore, BlobStore};
pub use server::error::{ApiError, ApiResult};
pub use server::state::HostState;
pub use server::{HostConfig, HostServer, RunningHost};
