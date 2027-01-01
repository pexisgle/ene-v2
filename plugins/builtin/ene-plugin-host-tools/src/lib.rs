//! The built-in Host tools plugin (`ene.host-tools`): IANA-timezone schedules
//! (`schedule.v1`), the head-pinned `schedule` tool, and the ticker that turns a
//! due schedule into a `schedule.due` stimulus.
//!
//! The crate depends only on `ene-plugin-abi`, `ene-domain` and general
//! ecosystem crates, so the person can turn it off or replace it without
//! touching anything else ([plugins](docs/design/plugins.md) 5-1).

mod plugin;
pub mod schedule;
mod ticker;

pub use plugin::{HostToolsPlugin, HostToolsSession, PLUGIN_ID, SAFETY_RECHECK, SCHEDULE_TOOL};
