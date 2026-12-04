//! Operating-system integration: desktop observation, tray icon, and native input.
//!
//! Every adapter here exchanges plain data with its caller; no OS handle or
//! pointer crosses this crate's boundary.

pub mod computer;
mod observation;
pub use observation::{Observation, ObservedWindow, Window};
pub mod tray;

#[cfg(target_os = "linux")]
pub mod observe_linux;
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
pub mod window;
#[cfg(target_os = "linux")]
#[path = "window_x11.rs"]
pub mod window;
#[cfg(windows)]
pub mod windows;

/// A keyboard key every desktop adapter can press.
///
/// The names are the ones the model uses, and the set is closed so a typo is
/// reported instead of pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Space,
}

impl Key {
    /// The key with this name, or `None` when the name is not supported.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "Enter" => Some(Self::Enter),
            "Tab" => Some(Self::Tab),
            "Escape" => Some(Self::Escape),
            "Backspace" => Some(Self::Backspace),
            "Delete" => Some(Self::Delete),
            "Home" => Some(Self::Home),
            "End" => Some(Self::End),
            "PageUp" => Some(Self::PageUp),
            "PageDown" => Some(Self::PageDown),
            "ArrowUp" => Some(Self::ArrowUp),
            "ArrowDown" => Some(Self::ArrowDown),
            "ArrowLeft" => Some(Self::ArrowLeft),
            "ArrowRight" => Some(Self::ArrowRight),
            "Space" => Some(Self::Space),
            _ => None,
        }
    }
}
