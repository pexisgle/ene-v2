//! Whether the screen is locked.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(any(windows, target_os = "linux")))]
mod unavailable;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::ScreenLock;
#[cfg(not(any(windows, target_os = "linux")))]
pub use unavailable::ScreenLock;
#[cfg(windows)]
pub use windows::ScreenLock;
