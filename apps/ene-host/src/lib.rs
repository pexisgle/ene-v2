#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]

mod actor;
mod approval;
mod character;
mod chat;
mod cli;
mod configuration;
mod device;
mod error;
mod inbox;
mod journal;
mod keyring;
mod local;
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
mod tools;
mod voice;
mod work;
mod workspace;

pub use cli::HostArgs;
pub use server::run;

#[cfg(test)]
mod testing;
#[cfg(test)]
mod verification_tests;
