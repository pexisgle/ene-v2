//! Desktop capture and synthetic input, one native backend per platform.
//!
//! The host and the desktop share the types here so an approved tool call binds
//! to the exact desktop, region and action that was observed: a backend only
//! submits input while the call still matches the [`Desktop`] its frame came
//! from. Each platform module owns the native edge; this module keeps the
//! wire-facing types and dispatches to the backend the session runs on.

#[cfg(target_os = "linux")]
mod portal;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
pub(crate) mod x11;

#[cfg(windows)]
use self::windows as native;
#[cfg(target_os = "linux")]
use self::x11 as native;

use image::RgbImage;
use serde::Deserialize;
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

/// The desktop an action is bound to.
///
/// Capture records one of these; input re-reads it and refuses to submit when
/// the focus, the region or the input counter moved in between.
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

/// One desktop action requested by the host.
#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Input {
    /// Capture the focused application.
    Screenshot,
    Move {
        frame_id: String,
        x: u32,
        y: u32,
    },
    Click {
        frame_id: String,
        x: u32,
        y: u32,
        button: Click,
    },
    Scroll {
        frame_id: String,
        x: u32,
        y: u32,
        steps: i32,
    },
    TypeText {
        frame_id: String,
        text: String,
    },
    Key {
        frame_id: String,
        key: String,
    },
}

/// The key names [`Input::Key`] accepts, the ones the model uses.
///
/// The set is closed so a typo is reported instead of pressed; every backend
/// maps each of these names.
pub const KEYS: [&str; 14] = [
    "Enter",
    "Tab",
    "Escape",
    "Backspace",
    "Delete",
    "Home",
    "End",
    "PageUp",
    "PageDown",
    "ArrowUp",
    "ArrowDown",
    "ArrowLeft",
    "ArrowRight",
    "Space",
];

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Click {
    Left,
    Right,
    Double,
}

/// A submission that stopped part way through and may already have taken effect.
#[derive(Debug)]
pub struct UncertainInput;

impl std::fmt::Display for UncertainInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Only part of the input was submitted. Capture a screenshot and verify the actual \
             result before taking further action.",
        )
    }
}

impl std::error::Error for UncertainInput {}

/// Whether synthetic desktop input can be submitted on this platform.
#[must_use]
pub fn available() -> bool {
    #[cfg(windows)]
    return true;
    #[cfg(target_os = "linux")]
    return if portal_session() {
        std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|value| !value.is_empty())
    } else {
        std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty())
    };
    #[cfg(not(any(windows, target_os = "linux")))]
    false
}

/// Whether this session's desktop runs behind the portal.
#[must_use]
pub fn portal_session() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty())
}

/// Whether capture can run without asking the user to pick a window.
#[must_use]
pub fn automatic_capture_available() -> bool {
    available() && !portal_session()
}

/// Runs desktop work in the coordinate space the platform expects.
#[cfg(target_os = "linux")]
pub fn physical<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    native::physical(f)
}

#[cfg(windows)]
pub fn physical<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    native::physical(f)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn physical<T>(_: impl FnOnce() -> Result<T>) -> Result<T> {
    anyhow::bail!("desktop capability unavailable")
}

/// The focused application's desktop, or an error naming why it is unavailable.
#[cfg(any(target_os = "linux", windows))]
pub fn desktop() -> Result<Desktop> {
    native::desktop()
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn desktop() -> Result<Desktop> {
    anyhow::bail!("desktop capability unavailable")
}

/// Captures the focused application without a share dialog.
#[cfg(any(target_os = "linux", windows))]
pub fn capture(region: Bounds) -> Result<RgbImage> {
    native::capture(region)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn capture(_: Bounds) -> Result<RgbImage> {
    anyhow::bail!("desktop capability unavailable")
}

/// Captures through the screen portal, which asks the user to pick a surface.
#[cfg(target_os = "linux")]
pub async fn portal_capture() -> Result<RgbImage> {
    portal::capture().await
}

#[cfg(not(target_os = "linux"))]
pub async fn portal_capture() -> Result<RgbImage> {
    anyhow::bail!("screen portal unavailable")
}

/// Submits one input action against the desktop it was verified against.
#[cfg(any(target_os = "linux", windows))]
pub fn send(
    action: &Input,
    coordinates: Option<(i32, i32)>,
    desktop: Desktop,
    permitted: &impl Fn() -> bool,
) -> Result<()> {
    native::send(action, coordinates, desktop, permitted)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn send(_: &Input, _: Option<(i32, i32)>, _: Desktop, _: &impl Fn() -> bool) -> Result<()> {
    anyhow::bail!("desktop capability unavailable")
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
