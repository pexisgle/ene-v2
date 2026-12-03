//! Bounded Wasm plugin execution shared by the host and desktop.
//!
//! Packages are snapshot before execution and never see a filesystem, a socket
//! or a clock they were not granted: a guest reaches the host only through the
//! two Core ABI imports, and every one of those calls is charged to the
//! invocation that is running.
#![cfg(not(target_family = "wasm"))]

mod contract;
pub mod instance;
pub mod limits;
mod package;

pub use package::{Package, PluginRoots};

/// Every internal failure is an `anyhow` error; callers at the Connect boundary
/// translate it into a status without leaking guest or credential context.
type Result<T> = anyhow::Result<T>;
