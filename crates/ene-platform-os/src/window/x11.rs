//! What ene's own X11 windows need of the desktop beyond what GPUI offers. On
//! Wayland GPUI offers it all.

use crate::{Bounds, x11::display};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use x11rb::{
    connection::Connection as _,
    protocol::{
        shape::{ConnectionExt as _, SK, SO},
        xproto::{ClipOrdering, Rectangle},
    },
};

/// One of ene's own X11 windows.
#[derive(Clone, Copy, Debug)]
pub struct OwnWindow(u32);

impl OwnWindow {
    /// The X11 window behind `window`, or `None` on Wayland.
    pub fn of(window: &impl HasWindowHandle) -> Option<Self> {
        match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Xlib(raw) => u32::try_from(raw.window).ok().map(Self),
            RawWindowHandle::Xcb(raw) => Some(Self(raw.window.get())),
            _ => None,
        }
    }

    /// Leaves only `area` of the window, in physical pixels from its corner, for
    /// the pointer to hit. Clicks on the rest reach whatever is behind.
    pub fn exist_only_in(self, area: Bounds) {
        let Ok(display) = display() else {
            return;
        };
        let area = Rectangle {
            x: area.x.try_into().unwrap_or(0),
            y: area.y.try_into().unwrap_or(0),
            width: area.width.try_into().unwrap_or(u16::MAX),
            height: area.height.try_into().unwrap_or(u16::MAX),
        };
        let connection = &display.connection;
        let shaped = connection.shape_rectangles(
            SO::SET,
            SK::INPUT,
            ClipOrdering::UNSORTED,
            self.0,
            0,
            0,
            &[area],
        );
        if shaped.is_ok() {
            let _sent = connection.flush();
        }
    }
}
