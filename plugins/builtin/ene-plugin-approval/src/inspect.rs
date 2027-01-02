//! Call inspection: what one call looks like to the screening stages.
//!
//! [`shape`] reads one call into the facts every stage judges it by, [`shell`]
//! reads a command line and [`actions`] says what a program does.

pub(crate) mod actions;
pub(crate) mod shape;
pub(crate) mod shell;
