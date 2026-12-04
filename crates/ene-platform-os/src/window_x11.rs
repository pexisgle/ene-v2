//! Keeps the X11 pod window on screen while it grows.
//!
//! X11 resizes a window from its top-left corner, so a pod that gets taller
//! would run off the bottom of the screen. This mirrors the Windows anchor:
//! the bottom edge stays where it was and the window stays in the work area.
//! Wayland does not let clients place their windows, so it has no handle here.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::sync::OnceLock;
use x11rb::{
    connection::Connection as _,
    protocol::xproto::{AtomEnum, ConfigureWindowAux, ConnectionExt as _, Screen},
    rust_connection::RustConnection,
};

/// The process-wide connection and the screen index it was opened for.
struct Display {
    connection: RustConnection,
    screen: usize,
}

static DISPLAY: OnceLock<Option<Display>> = OnceLock::new();

fn display() -> Option<&'static Display> {
    DISPLAY
        .get_or_init(|| {
            let (connection, screen) = x11rb::connect(None).ok()?;
            Some(Display { connection, screen })
        })
        .as_ref()
}

/// A rectangle in root-window pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

/// The pod's X11 window.
#[derive(Clone, Copy, Debug)]
pub struct PodWindow(u32);

impl PodWindow {
    /// The X11 window behind `window`, or `None` on Wayland or another platform.
    pub fn for_window(window: &impl HasWindowHandle) -> Option<Self> {
        match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Xlib(raw) => u32::try_from(raw.window).ok().map(Self),
            RawWindowHandle::Xcb(raw) => Some(Self(raw.window.get())),
            _ => None,
        }
    }

    /// The window's rectangle in root coordinates.
    fn frame(self, display: &Display, screen: &Screen) -> Option<Rect> {
        let connection = &display.connection;
        let geometry = connection.get_geometry(self.0).ok()?.reply().ok()?;
        let origin = connection
            .translate_coordinates(self.0, screen.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        Some(Rect {
            left: origin.dst_x.into(),
            top: origin.dst_y.into(),
            width: geometry.width.into(),
            height: geometry.height.into(),
        })
    }

    /// The bottom edge, in root coordinates.
    pub fn bottom(self) -> Option<i32> {
        let display = display()?;
        let screen = display.connection.setup().roots.get(display.screen)?;
        self.frame(display, screen)
            .map(|frame| frame.top + frame.height)
    }

    /// Moves the window so its bottom edge sits at `target_bottom`, inside the
    /// desktop's work area.
    pub fn anchor_bottom(self, target_bottom: i32) {
        let Some(display) = display() else {
            return;
        };
        let Some(screen) = display.connection.setup().roots.get(display.screen) else {
            return;
        };
        let Some(frame) = self.frame(display, screen) else {
            return;
        };
        let (left, top) = anchored_origin(frame, target_bottom, work_area(display, screen));
        if (left, top) == (frame.left, frame.top) {
            return;
        }
        let position = ConfigureWindowAux::new().x(left).y(top);
        let _moved = display
            .connection
            .configure_window(self.0, &position)
            .ok()
            .and_then(|cookie| cookie.check().ok());
    }
}

/// The work area the window manager publishes, or the whole screen.
fn work_area(display: &Display, screen: &Screen) -> Rect {
    let whole = Rect {
        left: 0,
        top: 0,
        width: screen.width_in_pixels.into(),
        height: screen.height_in_pixels.into(),
    };
    let connection = &display.connection;
    let published = connection
        .intern_atom(true, b"_NET_WORKAREA")
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .filter(|reply| reply.atom != x11rb::NONE)
        .and_then(|reply| {
            connection
                .get_property(false, screen.root, reply.atom, AtomEnum::CARDINAL, 0, 4)
                .ok()?
                .reply()
                .ok()
        })
        .and_then(|reply| {
            let values = reply.value32()?.collect::<Vec<_>>();
            let [left, top, width, height] = values.get(..4)?.try_into().ok()?;
            Some(Rect {
                left: i32::try_from(left).ok()?,
                top: i32::try_from(top).ok()?,
                width: i32::try_from(width).ok()?,
                height: i32::try_from(height).ok()?,
            })
        })
        .filter(|area| area.width > 0 && area.height > 0);
    published.unwrap_or(whole)
}

/// Where the window goes so its bottom sits at `bottom` and it fits in `area`.
fn anchored_origin(frame: Rect, bottom: i32, area: Rect) -> (i32, i32) {
    let right = area.left + area.width;
    let lowest = area.top + area.height;
    (
        frame
            .left
            .clamp(area.left, (right - frame.width).max(area.left)),
        (bottom - frame.height).clamp(area.top, (lowest - frame.height).max(area.top)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Rect = Rect {
        left: 0,
        top: 0,
        width: 1600,
        height: 1000,
    };

    #[test]
    fn a_taller_pod_keeps_its_bottom_edge() {
        let grown = Rect {
            left: 1092,
            top: 704,
            width: 444,
            height: 560,
        };
        assert_eq!(anchored_origin(grown, 936, AREA), (1092, 376));
    }

    #[test]
    fn a_pod_taller_than_the_screen_starts_at_the_top() {
        let grown = Rect {
            left: 1092,
            top: 0,
            width: 444,
            height: 1200,
        };
        assert_eq!(anchored_origin(grown, 936, AREA), (1092, 0));
    }

    #[test]
    fn a_pod_dragged_off_screen_comes_back_inside() {
        let dragged = Rect {
            left: 1400,
            top: 900,
            width: 444,
            height: 232,
        };
        assert_eq!(anchored_origin(dragged, 1132, AREA), (1156, 768));
    }
}
