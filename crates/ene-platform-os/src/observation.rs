//! The window in front, and how long the person has been away.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(any(windows, target_os = "linux")))]
mod unavailable;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::Observer;
#[cfg(not(any(windows, target_os = "linux")))]
pub use unavailable::Observer;
#[cfg(windows)]
pub use windows::Observer;

/// What the desktop tells at one moment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observation {
    /// The window in front; absent when there is none, or it tells nothing.
    pub window: Option<Window>,
    /// Seconds since the last input, where the system tells.
    pub idle_seconds: Option<u64>,
}

/// A window's title and the name of the application it belongs to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Window {
    pub title: String,
    pub app_id: String,
}

impl Window {
    /// The window these describe, or `None` when they say nothing.
    #[cfg(any(windows, target_os = "linux"))]
    fn described(title: String, app_id: String) -> Option<Self> {
        (!title.is_empty() || !app_id.is_empty()).then_some(Self { title, app_id })
    }
}
