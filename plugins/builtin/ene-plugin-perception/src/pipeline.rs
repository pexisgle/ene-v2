//! The stimulus screening stages, in the one order the plugin runs them: mask
//! the text and drop a blocked app, check the companion's frequency rules and
//! budget, then ask the triage model.

pub(crate) mod budget;
pub(crate) mod mask;
pub(crate) mod throttle;
pub(crate) mod triage;
