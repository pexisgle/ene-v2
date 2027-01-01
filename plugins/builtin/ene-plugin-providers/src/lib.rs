//! Standard built-in cloud and compatible model provider Host plugin.
//!
//! One table of adapter descriptors ([`adapters`]) drives the whole plugin.
//! The plugin stores no conversation data and never writes an API key into
//! an error.

mod adapters;
mod client;
mod plugin;

pub use plugin::{CloudProvidersPlugin, CloudProvidersSession};
