//! Native windows and input for the overlay thread.

#[cfg(any(windows, target_os = "linux"))]
pub(crate) mod native;
#[cfg(target_os = "linux")]
pub(crate) mod wayland;
