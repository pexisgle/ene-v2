#![forbid(unsafe_code)]

//! The normalized core SQLite database (`ene.sqlite`), the host-managed
//! plugin key-value storage, and the credential boundary of the ene host.
//!
//! This crate is pure storage: every rule about what a row means lives in
//! `ene-host-kernel`, not here. It keeps the master message log and each
//! companion's continuous timeline over it ([`timeline`]), the companions
//! themselves ([`companions`]), each companion's turns and their model
//! inputs and responses for reasoning replay ([`turns`]), parallel work
//! ([`work`]), whole JSON records with optimistic locking ([`records`]),
//! plugin KV split into conversation data and settings ([`plugin_kv`]),
//! per-day model usage ([`usage`]), and the secrets that never touch the
//! database ([`credentials`]).
//!
//! Erasure is physical: deleted rows are zeroed (`secure_delete`) and the
//! write-ahead log is checkpointed away ([`db::CoreStore::flush_erasure`]).

pub mod companions;
pub mod credentials;
pub mod db;
pub mod plugin_kv;
pub mod records;
pub mod timeline;
pub mod turns;
pub mod usage;
pub mod work;

pub use db::{CoreStore, Result, StoreError};
