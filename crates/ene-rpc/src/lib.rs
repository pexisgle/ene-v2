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
pub use params::{CONTEXT_WINDOW_RANGE, ModelParams};

/// The type name a refused call's `ErrorDetail` carries.
pub const ERROR_DETAIL: &str = "ene.host.v2.ErrorDetail";

/// The reason the host attached to a refused call, or `Unspecified` when it
/// attached none this build knows.
#[must_use]
pub fn error_reason(error: &connectrpc::ConnectError) -> ErrorReason {
    use base64::Engine as _;
    let base64 = base64::engine::general_purpose::STANDARD_NO_PAD;
    error
        .details
        .iter()
        .filter(|detail| detail.type_url.ends_with(ERROR_DETAIL))
        .filter_map(|detail| {
            base64
                .decode(detail.value.as_deref()?.trim_end_matches('='))
                .ok()
        })
        .filter_map(|bytes| <ErrorDetail as buffa::Message>::decode_from_slice(&bytes).ok())
        .find_map(|detail| detail.reason.as_known())
        .unwrap_or(ErrorReason::Unspecified)
}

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
