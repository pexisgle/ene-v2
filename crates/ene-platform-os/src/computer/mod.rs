//! Desktop capture, one native backend per platform.
//!
//! The desktop reads a frame of the focused application; driving other
//! applications is a plugin's job, not this crate's. Each platform module owns
//! the native edge; this module keeps the wire-facing types and dispatches to
//! the backend the session runs on.

#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
pub(crate) mod x11;

#[cfg(windows)]
use self::windows as native;
#[cfg(target_os = "linux")]
use self::x11 as native;

use image::RgbImage;
use std::time::{Duration, Instant};

type Result<T, E = anyhow::Error> = std::result::Result<T, E>;

/// A desktop rectangle in the platform's physical screen coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// The desktop a capture reads.
///
/// A frame records one of these, and comparing a later reading with it says
/// whether the person moved to another application while it was taken.
#[derive(Clone, Copy, Debug)]
pub struct Desktop {
    pub focus: u64,
    pub region: Bounds,
    /// Instant of the last observable input, on platforms that report idleness.
    pub activity: Option<Instant>,
    /// Monotonic input counter, on platforms that expose one.
    pub tick: Option<u32>,
}

impl Desktop {
    /// Whether two readings describe the same desktop within the sampling slack.
    #[must_use]
    pub fn matches(self, other: Self) -> bool {
        self.focus == other.focus
            && self.region == other.region
            && self.tick == other.tick
            && match (self.activity, other.activity) {
                (None, None) => true,
                (Some(old), Some(new)) => {
                    old.saturating_duration_since(new)
                        .max(new.saturating_duration_since(old))
                        <= Duration::from_millis(100)
                }
                _ => false,
            }
    }
}

/// A submission that stopped part way through and may already have taken effect.
#[derive(Debug)]
pub struct UncertainInput;

impl std::fmt::Display for UncertainInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Only part of the call was submitted. Capture a screenshot and verify the actual \
             result before taking further action.",
        )
    }
}

impl std::error::Error for UncertainInput {}

/// Whether this session's desktop runs on Wayland.
#[must_use]
pub fn wayland_session() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty())
}

/// Whether the screen can be captured here without asking the user to pick a
/// window.
#[must_use]
pub fn automatic_capture_available() -> bool {
    #[cfg(windows)]
    return true;
    #[cfg(target_os = "linux")]
    return !wayland_session()
        && std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty());
    #[cfg(not(any(windows, target_os = "linux")))]
    false
}

/// Runs desktop work in the coordinate space the platform expects.
#[cfg(any(target_os = "linux", windows))]
pub fn physical<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    native::physical(f)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn physical<T>(_: impl FnOnce() -> Result<T>) -> Result<T> {
    anyhow::bail!("desktop capture unavailable")
}

/// The focused application's desktop, or an error naming why it is unavailable.
#[cfg(any(target_os = "linux", windows))]
pub fn desktop() -> Result<Desktop> {
    native::desktop()
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn desktop() -> Result<Desktop> {
    anyhow::bail!("desktop capture unavailable")
}

/// Captures the focused application without a share dialog.
#[cfg(any(target_os = "linux", windows))]
pub fn capture(region: Bounds) -> Result<RgbImage> {
    native::capture(region)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn capture(_: Bounds) -> Result<RgbImage> {
    anyhow::bail!("desktop capture unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desktop(region: Bounds) -> Desktop {
        Desktop {
            focus: 1,
            region,
            activity: None,
            tick: None,
        }
    }

    #[test]
    fn desktop_identity_ignores_absent_signals() {
        let region = Bounds {
            x: 0,
            y: 0,
            width: 8,
            height: 6,
        };
        assert!(desktop(region).matches(desktop(region)));
        assert!(!desktop(region).matches(Desktop {
            tick: Some(1),
            ..desktop(region)
        }));
        assert!(!desktop(region).matches(desktop(Bounds { width: 7, ..region })));
    }
}
