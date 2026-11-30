//! OS-specific desktop integration.

#[cfg(any(windows, target_os = "linux"))]
pub(crate) mod native;

#[cfg(windows)]
pub(crate) mod windows;

#[cfg(target_os = "linux")]
pub(crate) mod wayland;

#[cfg(any(windows, test))]
mod windows_outputs;

#[cfg(target_os = "linux")]
pub(crate) mod toplevel;
#[cfg(any(windows, target_os = "linux", test))]
mod window_input;
