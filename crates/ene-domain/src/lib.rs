//! The pure domain types ene shares between `ene-protocol`, `ene-plugin-abi`,
//! `ene-store` and `ene-host-kernel`: identifiers, value types, settings
//! validation, the inline expression parser, the loopback network guards,
//! the standard resource DTOs, and the data behind the safety invariants.
//!
//! Everything here is a pure function of its inputs: no IO, no database, no
//! async, no credentials.

pub mod character;
pub mod expression;
pub mod id;
pub mod net;
pub mod resources;
pub mod safety;
pub mod settings;
pub mod types;
