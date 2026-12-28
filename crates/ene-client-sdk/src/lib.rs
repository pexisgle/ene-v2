#![forbid(unsafe_code)]

//! Lightweight Rust SDK for implementing `Presence` and `Node` clients.
//!
//! The SDK speaks the wire protocol defined in `ene-protocol` — and nothing
//! else: it depends only on `ene-protocol` and `ene-domain`, never on the
//! host kernel, the store or any plugin crate.
//!
//! - [`http`]: [`HostHttpClient`](http::HostHttpClient), the typed `/v1/*`
//!   client, and [`SdkError`](http::SdkError), the error every transport
//!   shares.
//! - [`control`]: [`ControlSession`](control::ControlSession), the Control WS
//!   client with `hello`/`welcome` auth, `last_seq` tracking for resume, and
//!   `ping`/`pong` keepalive.
//! - [`voice`]: [`VoiceSession`](voice::VoiceSession), the Voice WS client
//!   for JSON control frames and `"EV"`-headed binary audio frames.
//! - [`node`]: [`CallTracker`](node::CallTracker), the pure `call_id`
//!   idempotency and 300-second unfinished-call tracker a `Node`
//!   implementation needs.

pub mod control;
pub mod http;
pub mod node;
pub mod voice;
mod ws;

pub use http::{HostHttpClient, RemoteError, SdkError};
