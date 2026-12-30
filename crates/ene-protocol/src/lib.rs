#![forbid(unsafe_code)]

//! Wire DTOs, Control WS frames, and HTTP API types.
//!
//! This crate is the single definition source for the wire protocol in
//! `docs/api.md`: [`envelope`] holds the common frame wrapper and the
//! protocol versions, [`control`] the WebSocket messages,
//! [`http`] the `/v1/*` bodies.
//! Domain concepts — identifiers, `ToolDef`, `StimulusKind`,
//! `Expression`, the settings declarations — come from
//! `ene-domain` and are reused directly rather than duplicated here.

pub mod control;
pub mod envelope;
pub mod http;

pub use http::derive_pairing_sas;
