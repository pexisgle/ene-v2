//! The standard built-in approval Host plugin (`ene.approval`): the
//! Auto-First screening every external tool call passes before it runs.
//!
//! The plugin answers two hooks and the audit action set ([work](docs/design/work.md) 3-2):
//!
//! - `before_tool` (critical, so the kernel fails closed without it) decides
//!   one `FrozenCall` in three stages. `policy::rules` holds the fast static
//!   stage: the person's rules, the MCP presets, the order the design fixes,
//!   the calls that are never let straight through, and the scopes an answer
//!   grants. `policy::decision` asks the Auto decision model and classifies
//!   the tools of an MCP server, degrading to a confirmation instead of a
//!   failure.
//! - `after_tool` records what ran in `audit`, which also answers `audit.list`.
//! - `on_history_erased` drops the session grants and the audit count when this
//!   plugin's own data is reset; what lasts is only in the plugin's KV.
//!
//! `ApprovalPlugin` is the factory the host wires: it keeps the work-session
//! grants across settings reloads and starts one `ApprovalSession` per set of
//! settings, and the session answers the hooks and actions.
//!
//! `inspect::shape` reads one call into the facts every stage judges it by,
//! `inspect::shell` reads a command line and `inspect::actions` says what a
//! program does.

mod audit;
mod inspect;
mod plugin;
mod policy;
mod settings;

pub use plugin::{ApprovalPlugin, ApprovalSession};

pub const PLUGIN_ID: &str = "ene.approval";

pub(crate) const DECISION_SLOT: &str = "approval.decision";

pub(crate) const BEFORE_TOOL_TIMEOUT_MS: u32 = 15_000;

pub(crate) const AFTER_TOOL_TIMEOUT_MS: u32 = 3_000;
