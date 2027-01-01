//! The built-in perception Host plugin (`ene.perception`): advisory watch and
//! event screening for proactive stimuli.
//!
//! One `on_stimulus` hook covers screen observations, node events and time
//! passage, in one linear path: mask the text and drop a blocked app, check the
//! companion's own frequency rules, ask the triage model, then spend the budget
//! only for a stimulus certain to reach the head.
//!
//! The person's own words and touch only set the unanswered streak back, and
//! every kind this plugin does not screen passes untouched. A `local_only`
//! observation fails closed on a summary a triage actually answered; a quiet hour
//! sends a gesture instead of speech. The hook is `critical: false`: a failure
//! inside it must never take the attention layer down, and what it stores are
//! times and counts, never conversation data.

mod config;
mod pipeline;
mod plugin;

pub use plugin::{PerceptionPlugin, PerceptionSession};
