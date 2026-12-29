#![forbid(unsafe_code)]

//! The Host plugin contract (`ene-plugin-abi`) built-in Rust plugins
//! (`crates/ene-plugin-*`) implement in-process, and the `plugin.json`
//! packages a person adds at runtime are installed from.
//!
//! - [`descriptor`]: the `PluginDescriptor` every plugin declares and the
//!   declarative `plugin.json` manifest (`mcp_servers`, `acp_agent`, one
//!   roundtrip `hooks`, `skills/`, `settings`) an external package installs
//!   from. There is no bidirectional `stdio` JSON-RPC contract: external
//!   packages speak MCP, ACP or one roundtrip of JSON over a command or a
//!   URL per hook.
//! - [`hooks`]: the input and output types of the standard hooks, one typed
//!   method per hook on the `Extension` contract.
//! - [`actions`]: the typed DTOs of the standard `action_sets` the settings
//!   screen renders.
//! - [`model`]: the model invocation DTOs of the four basic modalities, on
//!   `rig-core`'s native message and streaming types for the language one.
//! - [`host`]: the `HostPlugin` / `Extension` / `ModelProvider` /
//!   `WorkHarness` contracts and the `HostContext` callback surface the host
//!   hands a plugin, in the same process and with no serialization boundary
//!   of its own.
//!
//! All message types are serializable, schema-driven data types so a future
//! WASM component adapter can connect to the same contract.

pub mod actions;
pub mod descriptor;
pub mod hooks;
pub mod host;
pub mod model;
