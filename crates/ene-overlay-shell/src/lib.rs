//! Platform selection for the desktop avatar overlay.
#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
mod visibility;
#[cfg(target_os = "linux")]
pub mod wayland;
#[cfg(target_os = "linux")]
pub mod wayland_events;
