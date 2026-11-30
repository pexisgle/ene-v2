//! The shared contract generated from `host.proto`. Wasm builds expose the
//! Protobuf messages, and native builds also expose Connect services.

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
pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/_connectrpc.rs"));
    pub use ene::host::v2::*;
}
pub use wire::*;

#[cfg(all(not(target_family = "wasm"), feature = "client"))]
mod client;
#[cfg(all(not(target_family = "wasm"), feature = "client"))]
pub use client::connect;
#[cfg(all(not(target_family = "wasm"), feature = "client-tls"))]
pub use client::{connect_remote, validate_remote_endpoint};

pub mod pcm;
pub mod provider_choices;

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

impl Rule {
    /// Explicit modes take precedence over the Boolean used by older records.
    pub fn effective_mode(&self) -> RuleEffect {
        match self.effect_mode.as_known() {
            Some(mode) if mode != RuleEffect::RULE_EFFECT_UNSPECIFIED => mode,
            _ if self.allow => RuleEffect::RULE_EFFECT_ALLOW,
            _ => RuleEffect::RULE_EFFECT_DENY,
        }
    }
}
