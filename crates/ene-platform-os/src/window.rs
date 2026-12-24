//! What ene's own windows need of the desktop beyond what their toolkit offers.
//!
//! Callers get an opaque [`OwnWindow`]; no native handle crosses this boundary,
//! so the app crate can forbid `unsafe` entirely.

#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod x11;

#[cfg(windows)]
pub use windows::{OwnWindow, Side};
#[cfg(target_os = "linux")]
pub use x11::OwnWindow;
