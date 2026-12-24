//! Follows a window of another application, for an avatar that sits on it.

#[cfg(not(windows))]
mod unavailable;
#[cfg(windows)]
mod windows;

#[cfg(not(windows))]
pub use unavailable::ForegroundWindow;
#[cfg(windows)]
pub use windows::ForegroundWindow;
