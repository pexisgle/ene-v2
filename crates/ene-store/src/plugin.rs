//! The host-managed plugin storage: the key-value storage every host plugin
//! gets ([`kv`]) and the namespaced hybrid search index plugins share
//! ([`index`]).

pub mod index;
pub mod kv;
