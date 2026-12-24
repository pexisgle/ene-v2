//! The host: one process that owns the companions and everything they remember.
//!
//! A request comes in through [`server`], runs as a job on the one [`actor`], and
//! is kept by [`store`]. Work that waits on something else, a model, a plugin or the
//! network, runs beside the actor and hands its result back as another job.
//!
//! - What a companion does: [`chat`] answers, [`voice`] speaks and listens,
//!   [`work`] carries out what takes longer, [`schedule`] does it later, and
//!   [`memory`] and [`skills`] keep what it learned.
//! - What it does it with: [`agent`] runs a model over the [`tools`], every call of
//!   which passes [`approval`]. The tools come from the [`workspace`], from MCP
//!   servers ([`mcp`]) and from a [`device`].
//! - What it reaches: a [`connection`] names a provider, [`model`] speaks to it,
//!   [`local`] runs models here, and [`plugins`] add providers and hooks. What stays
//!   open for the next caller is kept, and ended, by [`running`].

#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]

mod actor;
mod agent;
mod approval;
mod chat;
mod cli;
mod companion;
mod configuration;
mod connection;
mod credentials;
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
mod running;
mod schedule;
mod server;
mod settings;
mod skills;
mod store;
mod tools;
mod voice;
mod work;
mod workspace;

pub use cli::HostArgs;
pub use server::run;

#[cfg(test)]
mod scenarios;
#[cfg(test)]
mod testing;
