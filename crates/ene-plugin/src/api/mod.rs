//! Extension operations, events and host services.
//!
//! Payloads live in capability modules; the shared wire enums are in [`wire`].
mod audio;
mod character;
mod embedding;
mod generation;
mod harness;
mod hook;
mod http;
mod tool;
mod wire;

pub use audio::*;
pub use character::*;
pub use embedding::*;
pub use generation::*;
pub use harness::*;
pub use hook::*;
pub use http::*;
pub use tool::*;
pub use wire::*;
