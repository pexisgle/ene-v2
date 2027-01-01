//! Standard built-in memory Host plugin (`ene.memory`): a companion's `Growth`,
//! two premise memos, `Mind`, episodic memories, `SKILL.md` documents and the
//! work-session `context_memory`, all on the [`HostContext`](ene_plugin_abi::host::HostContext)
//! the host hands it.
//!
//! `before_turn` keeps `Growth` and the premise memos in the cached
//! `static_prefix` and puts `Mind` and the recalled memories in the per-turn
//! `dynamic_tail` ([`recall`]); a premise edited mid-conversation rides the tail
//! until a compaction rebuilds the prefix. `on_compact` thinks first and writes
//! once ([`compact`]). `SKILL.md` documents live on disk ([`skills`]), and
//! `memory.v1` / `skill.v1` together with the `memory`, `skill_manage` and
//! `context_memory` tools are the one way in ([`actions`], [`storage`]).

mod actions;
mod compact;
mod plugin;
mod recall;
mod settings;
mod skills;
mod storage;

pub use plugin::{MemoryPlugin, MemorySession};

/// The plugin id every host, route and `plugin.json` names this plugin by.
pub const PLUGIN_ID: &str = "ene.memory";

/// The model slot the reflection and Slow Reflection calls use.
pub(crate) const REFLECTION_SLOT: &str = "memory.reflection";
/// The model slot the episodic embeddings use.
pub(crate) const EMBEDDING_SLOT: &str = "memory.embedding";
