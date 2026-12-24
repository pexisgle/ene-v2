#![forbid(unsafe_code)]

//! The programs the host and the desktop run beside themselves: where their
//! files come from, what they are started with, how their processes are contained,
//! and how those that are MCP servers are spoken with.

pub mod download;
pub mod mcp;
pub mod process;
pub mod staged;
pub mod template;
