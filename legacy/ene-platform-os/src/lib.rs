//! What ene needs of the operating system: the window in front and pictures of
//! the screen, whether the screen is locked, the tray, and what its own windows
//! cannot ask of their toolkit.
//!
//! Each module says what every system offers and picks the file that offers it
//! here, so nobody who uses this crate asks which system it is. Callers exchange
//! plain data with it: no handle and no pointer crosses its boundary.

mod bounds;
pub use bounds::Bounds;
pub mod capture;
mod observation;
pub use observation::{Observation, Observer, Window};
pub mod perch;
mod screen_lock;
pub use screen_lock::ScreenLock;
pub mod tray;
#[cfg(any(windows, target_os = "linux"))]
pub mod window;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::cursor_position;
#[cfg(target_os = "linux")]
mod x11;

/// Whether this session's desktop runs on Wayland.
#[must_use]
pub fn wayland_session() -> bool {
    cfg!(target_os = "linux") && names_a_display("WAYLAND_DISPLAY")
}

/// Whether the environment variable `name` says which display to use.
fn names_a_display(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}
