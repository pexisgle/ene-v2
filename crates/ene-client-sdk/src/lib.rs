//! Lightweight Rust SDK for implementing `Presence` and `Node` clients. It speaks the
//! wire protocol defined in `ene-protocol` and depends only on `ene-protocol` and
//! `ene-domain`, never on the host kernel, the store or any plugin crate.
//!
//! - [`http`]: the typed `/v1/*` client ([`HostHttpClient`](http::HostHttpClient)) and
//!   the shared error ([`SdkError`](http::SdkError)).
//! - [`control`]: the Control WS client ([`ControlSession`]), with typed close
//!   metadata ([`ControlClose`]), typed events ([`ControlEvent`]), correlation-id
//!   requests and a split into [`ControlSender`] / [`ControlReceiver`].

pub mod control;
pub mod http;
mod ws;

pub use control::{
    ControlAuthMode, ControlClose, ControlConfig, ControlConnectOptions, ControlEvent,
    ControlReceiver, ControlSender, ControlSession,
};
pub use http::{HostHttpClient, RemoteError, SdkError};
