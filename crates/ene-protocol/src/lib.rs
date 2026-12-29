#![forbid(unsafe_code)]

//! Wire DTOs, Control WS / Voice WS frames, and HTTP API types.
//!
//! This crate is the single definition source for the wire protocol in
//! `docs/api.md`: [`envelope`] holds the common frame wrapper and the
//! protocol versions, [`control`] and [`voice`] the WebSocket messages,
//! [`http`] the `/v1/*` bodies, and [`schema`] generates their JSON Schemas.
//! Domain concepts — identifiers, `ToolDef`, `StimulusKind`,
//! `InteractionRequest`, `Expression`, the settings declarations — come from
//! `ene-domain` and are reused directly rather than duplicated here.

pub mod control;
pub mod envelope;
pub mod http;
pub mod schema;
pub mod voice;

pub use http::derive_pairing_sas;
