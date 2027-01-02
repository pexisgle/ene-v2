//! The plugin registry and the safety invariants the kernel enforces over the
//! hook chain. Enabled-ness and the declared `critical` hooks live in the
//! `records` table, so a plugin that fails to load still blocks the calls it
//! protects.
//!
//! 1. Veto: the strictest `before_tool` verdict wins, and one `Deny` is final.
//! 2. Fail-closed: an enabled `critical` hook that is missing, tripped, failing
//!    or slow refuses the call; an advisory one only logs.
//! 3. `FrozenCall`: hooks see the call the kernel will run, never a copy.
//! 4. `on_stimulus`: only a `StimulusPatch` is applied, so `kind`, `source` and
//!    `local_only` cannot be forged and `urgency` never rises.
//! 5. `head_pinned` tools are external-free, approved by the person and never
//!    screened by `before_tool`; any other tool the head asks for is refused.
//!
//! The parts live in the submodules beside this file: [`state`] holds what one
//! plugin is held in, [`registry`] loads, configures and runs the plugins,
//! [`hooks`] runs the hook chain the invariants above are enforced over, and
//! [`context`] is the callback surface one plugin gets.

mod context;
mod hooks;
mod registry;
mod state;

pub use context::{EraseGeneration, KernelEnvironment, KernelHostContext, StimulusHandle};
pub use registry::PluginRegistry;
pub use state::{
    BeforeToolDecision, KIND_PLUGIN_RUNTIME_META, OnStimulusOutcome, PluginHealth, PluginView,
    StoredPluginState,
};
