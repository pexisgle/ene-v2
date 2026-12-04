#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]

mod actor;
mod approval;
mod character;
mod chat;
mod config;
mod configuration;
mod device;
mod error;
mod journal;
mod keyring;
mod mcp;
mod memory;
mod model;
mod net;
mod plugins;
mod process;
mod schedule;
mod server;
mod skills;
mod state;
mod store;
mod voice;
mod web_search;
mod work;
mod workspace;

pub use config::HostArgs;
pub use plugins::runtime as plugin_runtime;
pub use server::run;

#[cfg(test)]
mod verification_tests;
