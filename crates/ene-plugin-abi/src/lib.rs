//! The Host plugin contract (`ene-plugin-abi`) every Rust plugin implements,
//! whether it is built into `ene` or runs as an external executable.
//!
//! - [`descriptor`]: the `PluginDescriptor` every plugin declares.
//! - [`hooks`]: the input and output types of the standard hooks, one typed
//!   method per hook on the [`host::Extension`] contract.
//! - [`actions`]: the typed DTOs of the standard `action_sets` the settings
//!   screen renders.
//! - [`model`]: the model invocation DTOs of the four basic modalities, on
//!   `rig-core`'s native message and streaming types for the language one.
//! - [`host`]: the contracts themselves, as `remoc` remote traits:
//!   [`host::PluginFactory`] (starting a session), [`host::SessionControl`]
//!   (letting it finish), [`host::Extension`], [`host::ModelProvider`], the
//!   [`host::HostService`] callbacks behind [`host::HostContext`], and the
//!   [`host::PluginHandle`] the host holds. One implementation serves a plugin
//!   in process and out of it, because the trait calls carry the same values
//!   either way.
//! - [`rpc`]: what the wire needs: the codec, the streaming, push and binary
//!   channels, the typed errors that keep a plugin's own failure kinds, the
//!   handshake, and the dedicated IPC transports (in-memory `duplex`, Windows
//!   Named Pipe, Unix Domain Socket).

pub mod actions;
pub mod descriptor;
pub mod hooks;
pub mod host;
pub mod model;
pub mod rpc;

#[cfg(any(test, feature = "testing"))]
pub mod testing;
