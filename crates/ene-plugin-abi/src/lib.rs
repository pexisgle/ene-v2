#![forbid(unsafe_code)]

//! The unified Host plugin contract (`ene-plugin-abi`), shared identically
//! by built-in Rust plugins (`ene-plugin-*`) and external or bundled
//! resident sidecar RPC plugins (`apps/ene-plugin-local-runtime`,
//! third-party plugins).
//!
//! - [`descriptor`]: the `PluginDescriptor` every plugin declares and the
//!   `plugin.json` manifest external plugins install from.
//! - [`hooks`]: the input and output types of the standard hooks, one typed
//!   method per hook on the `Extension` contract.
//! - [`actions`]: the typed DTOs of the standard `action_sets` the settings
//!   screen renders.
//! - [`model`]: the model invocation DTOs of the four basic modalities.
//! - [`host`]: the `HostPlugin` / `Extension` / `HostContext` traits that make
//!   built-in and sidecar plugins indistinguishable to the kernel.
//! - [`rpc`]: the bidirectional NDJSON JSON-RPC 2.0 codec resident sidecar
//!   plugins speak over stdio.
//!
//! All message types are serializable, schema-driven data types so a future
//! WASM component adapter can connect to the same contract.

pub mod actions;
pub mod descriptor;
pub mod hooks;
pub mod host;
pub mod model;
pub mod rpc;
