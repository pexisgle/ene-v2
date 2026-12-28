#![forbid(unsafe_code)]

//! The pure domain types ene shares between `ene-protocol`, `ene-plugin-abi`,
//! `ene-store` and `ene-host-kernel`: identifiers, value types, settings
//! validation, the inline expression parser, the data behind the safety
//! invariants, and the Japanese speech helpers.
//!
//! Everything here is a pure function of its inputs: no IO, no database, no
//! async, no credentials.

pub mod character;
pub mod expression;
pub mod id;
pub mod safety;
pub mod settings;
pub mod speech;
pub mod types;
