//! What ene's own windows need of the desktop beyond what GPUI offers.
//!
//! Callers get an opaque [`OwnWindow`]; no native handle crosses this boundary,
//! so the app crate can forbid `unsafe` entirely.

use crate::{
    Bounds,
    windows::{Monitor, hwnd, owner, restyle, window_bounds},
};
use ::windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{
        ClientToScreen, CreateRectRgnIndirect, GetWindowRgnBox, RGN_ERROR, SetWindowRgn,
    },
    UI::WindowsAndMessaging::{
        GUITHREADINFO, GetGUIThreadInfo, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOSIZE, SetWindowPos,
        WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    },
};
use raw_window_handle::HasWindowHandle;

/// How far beside a point a window starts, in physical pixels.
const GAP: i32 = 16;
/// How far below that point its bottom edge hangs, in physical pixels.
const DROP: i32 = 48;

/// One of ene's own windows. Holding one borrows nothing; the OS owns the window.
///
/// Every change here calls the window procedure before it returns, so it must
/// not be made while the toolkit updates the app that procedure answers with.
#[derive(Clone, Copy, Debug)]
pub struct OwnWindow(HWND);

/// Where a point lies from a window placed beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

impl OwnWindow {
    pub fn of(window: &impl HasWindowHandle) -> Option<Self> {
        hwnd(window).map(Self)
    }

    /// Leaves only `area` of the window, in physical pixels from the corner of
    /// what it draws. The rest is neither seen nor hit by the pointer.
    pub fn exist_only_in(self, area: Bounds) {
        let mut corner = POINT::default();
        // SAFETY: Windows validates the handle and moves the live point.
        let known = unsafe { ClientToScreen(self.0, &mut corner) }.as_bool();
        let Some(frame) = window_bounds(self.0).filter(|_| known) else {
            return;
        };
        let (left, top) = (corner.x - frame.x + area.x, corner.y - frame.y + area.y);
        let kept = if area.width == 0 || area.height == 0 {
            RECT::default()
        } else {
            RECT {
                left,
                top,
                right: left.saturating_add_unsigned(area.width),
                bottom: top.saturating_add_unsigned(area.height),
            }
        };
        let mut current = RECT::default();
        // SAFETY: Windows validates the handle and fills the live rectangle.
        let limited = unsafe { GetWindowRgnBox(self.0, &mut current) } != RGN_ERROR;
        // Setting it draws the window again, which asks for this again.
        if limited && current == kept {
            return;
        }
        // SAFETY: makes a region from a live rectangle.
        let region = unsafe { CreateRectRgnIndirect(&kept) };
        // SAFETY: the region is handed over: the window owns it from now on.
        let _set = unsafe { SetWindowRgn(self.0, Some(region), true) };
    }

    /// Never takes the keyboard, however it is clicked, and is not among the
    /// windows a person switches between.
    pub fn stay_passive(self) {
        restyle(self.0, WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, WS_EX_APPWINDOW);
    }

    /// Whether the pointer is this window's until its button is released.
    pub fn holds_pointer(self) -> bool {
        let Some(owner) = owner(self.0) else {
            return false;
        };
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: GUITHREADINFO is live and initialized with its size.
        unsafe { GetGUIThreadInfo(owner.thread, &mut info) }.is_ok() && info.hwndCapture == self.0
    }

    /// Moves the window beside `point`, inside the work area of its monitor, and
    /// says on which side of the window the point is then.
    pub fn stand_beside(self, point: (i32, i32)) -> Option<Side> {
        let area = Monitor::near(point)?.work;
        let frame = window_bounds(self.0)?;
        let right = Bounds {
            x: point.0 + GAP,
            ..frame
        };
        let (x, side) = if right.right() <= area.right() {
            (right.x, Side::Left)
        } else {
            let left = point.0 - GAP;
            (left.saturating_sub_unsigned(frame.width), Side::Right)
        };
        let placed = Bounds { x, ..frame }
            .resting_on(point.1 + DROP)
            .kept_in(area);
        let flags = SWP_NOSIZE | SWP_NOACTIVATE;
        // SAFETY: Windows validates the handle, and only the window's place and
        // z-order change.
        unsafe { SetWindowPos(self.0, Some(HWND_TOPMOST), placed.x, placed.y, 0, 0, flags) }
            .ok()?;
        Some(side)
    }
}
