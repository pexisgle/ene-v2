//! The shared contract generated from `host.proto`, plus the PCM helpers the
//! host and the desktop share.

/// The generated v2 contract.
// Suppresses style and size lints inside generated `_connectrpc.rs`; remove when
// codegen complies. `redundant_closure_for_method_calls` and
// `needless_pass_by_value` are pedantic, so `clippy::all` does not cover them
// and the generator trips both.
#[allow(
    missing_debug_implementations,
    clippy::all,
    clippy::too_many_lines,
    clippy::cognitive_complexity,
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
