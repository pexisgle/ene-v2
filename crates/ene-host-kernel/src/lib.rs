//! Host microkernel: the pure state machine, attention routing, the safety
//! pipeline, prompt assembly, model routing and dialogue execution, over plugins
//! that are reachable only through `ene-plugin-abi`.
//!
//! The kernel handle and what it is made of live in [`kernel`]; this root only
//! declares the modules and re-exports what the host app and the sibling modules
//! read.

mod dialogue;
pub mod error;
mod kernel;
pub mod models;
pub mod plugins;
mod resident;
pub mod settings;
pub mod state;

pub use dialogue::prompt;
pub use resident::clock;

pub use error::{KernelError, KernelResult};
pub use kernel::{Kernel, PluginConfig, Subscription};
pub use models::{
    BlobKeeper, ModelCatalog, ResolvedModel, SlotRequest, is_slot_configured, resolve_model_slot,
};
pub use plugins::{BeforeToolDecision, PluginHealth, PluginView};
pub use prompt::{DialoguePrompt, build_dialogue_messages};
pub use settings::HostSettings;
pub use state::{ClientHello, CompanionResidency, Frame, chat_payload};

pub(crate) use kernel::{
    KernelInner, attachment_text, gesture_only, refresh_blobs, stimulus_kind_from_name,
    stimulus_kind_name, stimulus_text, word,
};
