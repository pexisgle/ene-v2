//! The shared contract generated from `host.proto`, plus the PCM helpers the
//! host and the desktop share.

/// The generated v2 contract.
// Generated code is not held to the workspace lints. A lint the workspace sets
// by name is not covered by allowing its group, so those are named too.
#[allow(
    missing_debug_implementations,
    clippy::all,
    clippy::pedantic,
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    clippy::large_futures,
    clippy::redundant_closure_for_method_calls,
    clippy::needless_pass_by_value,
    clippy::cloned_instead_of_copied,
    clippy::implicit_clone,
    clippy::inefficient_to_string,
    clippy::manual_let_else
)]
mod wire {
    include!(concat!(env!("OUT_DIR"), "/_connectrpc.rs"));
    pub use ene::host::v2::*;
}
pub use wire::*;

#[cfg(feature = "client")]
mod client;
#[cfg(feature = "client")]
pub use client::connect;
#[cfg(feature = "client-tls")]
pub use client::{connect_remote, validate_remote_endpoint};

pub mod pcm;

mod roles;
pub use roles::ModelKind;

mod params;
pub use params::ModelParams;

/// The JSON record for protected host discovery and remote settings.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub struct HostTarget {
    pub endpoint: String,
    pub token: String,
}

impl std::fmt::Debug for HostTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("HostTarget").finish_non_exhaustive()
    }
}
