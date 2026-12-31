//! The normalized core SQLite database (`ene.sqlite`), the host-managed plugin
//! key-value storage and hybrid search index, and the credential boundary of the
//! ene host.
//!
//! This crate is pure storage: every rule about what a row means lives in
//! `ene-host-kernel`, not here. It keeps the master message log and each
//! companion's continuous timeline over it ([`timeline`]), the companions
//! themselves ([`companions`]), each companion's turns and their model inputs and
//! responses for reasoning replay ([`turns`]), the inbox a companion's loop
//! delivers from ([`inbox`]), whole JSON records with optimistic locking
//! ([`records`]), plugin KV split into conversation data and settings
//! ([`plugin_kv`]), the namespaced hybrid search index plugins share
//! ([`plugin_index`]), per-day model usage ([`usage`]), and the secrets that never
//! touch the database ([`credentials`]).
//!
//! One writer connection and a pool of read-only readers share the file in WAL
//! mode ([`db`]), so writes never wait for a reader and readers never wait for
//! each other. Both search indexes use the Japanese unigram/bigram tokenization
//! of [`japanese`], so one- and two-character words match.
//!
//! Erasure is physical: deleted rows are zeroed (`secure_delete`), the search
//! indexes are rewritten and the write-ahead log is checkpointed away
//! ([`db::CoreStore::flush_erasure`]), and the cached embeddings of the erased
//! rows are dropped in the same call.

pub mod clients;
pub mod companions;
pub mod credentials;
pub mod db;
pub mod inbox;
pub mod plugin_index;
pub mod plugin_kv;
pub mod records;
pub mod settings;
pub mod timeline;
pub mod turns;
pub mod usage;

pub(crate) mod japanese;
mod migrations;

pub use db::{CoreStore, Result, StoreError};
pub use settings::{AppConfig, SettingsStore};
