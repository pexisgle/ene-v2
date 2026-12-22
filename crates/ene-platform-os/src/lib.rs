//! Operating-system integration: desktop observation, tray icon, and native input.
//!
//! Every adapter here exchanges plain data with its caller; no OS handle or
//! pointer crosses this crate's boundary.

#[cfg(any(windows, target_os = "linux"))]
mod anchor;
pub mod computer;
pub mod extension;
mod observation;
pub use observation::{Observation, ObservedWindow, Window};
pub mod tray;

#[cfg(target_os = "linux")]
pub mod observe_linux;
#[cfg(target_os = "linux")]
#[path = "process_linux.rs"]
pub mod process;
#[cfg(not(target_os = "linux"))]
pub mod process;
#[cfg(target_os = "linux")]
pub mod screen_lock;

#[cfg(windows)]
#[path = "observe_windows.rs"]
mod sensor;
#[cfg(windows)]
pub use sensor::observe;

#[cfg(windows)]
pub mod perch;
#[cfg(windows)]
pub mod play;
#[cfg(windows)]
pub mod window;
#[cfg(target_os = "linux")]
#[path = "window_x11.rs"]
pub mod window;
#[cfg(windows)]
pub mod windows;
