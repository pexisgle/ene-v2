//! Overlay window adjustments for the frameless companion pod.
//!
//! Callers get an opaque [`PodWindow`]; no `HWND` or pointer crosses this
//! boundary, so the app crate can forbid `unsafe` entirely.

#![cfg(windows)]

use crate::anchor::{Rect, anchored_origin};
use crate::windows::monitor_info;
use raw_window_handle::HasWindowHandle;
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::{
        Dwm::{
            DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_NCRENDERING_POLICY,
            DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWINDOWATTRIBUTE,
            DwmSetWindowAttribute,
        },
        Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint, MonitorFromRect},
    },
    UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, GetWindowRect, HWND_TOPMOST, SET_WINDOW_POS_FLAGS, SW_HIDE,
        SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowLongPtrW, SetWindowPos,
        ShowWindow, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    },
};

/// A found pod window. Holding one borrows nothing; the OS owns the window.
#[derive(Clone, Copy, Debug)]
pub struct PodWindow(HWND);

impl PodWindow {
    pub fn for_window(window: &impl HasWindowHandle) -> Option<Self> {
        crate::windows::hwnd(window).map(Self)
    }

    /// The outer rectangle in the same coordinates that SetWindowPos accepts.
    fn frame(&self) -> Option<RECT> {
        let mut rect = RECT::default();
        // SAFETY: Windows validates the handle and writes to the live rectangle.
        unsafe { GetWindowRect(self.0, &mut rect) }.ok()?;
        Some(rect)
    }

    /// The work area, in physical pixels, of the monitor that holds `frame`.
    fn work_area(frame: &RECT) -> Option<RECT> {
        // SAFETY: `frame` is a live rectangle and the nearest monitor is requested.
        let monitor = unsafe { MonitorFromRect(frame, MONITOR_DEFAULTTONEAREST) };
        monitor_info(monitor).map(|info| info.rcWork)
    }

    /// Writes one DWM attribute whose value lives in `value`.
    fn set_attribute<T>(self, attribute: DWMWINDOWATTRIBUTE, value: &T) {
        // SAFETY: `value` is a live local, so the pointer and the size passed
        // describe one readable value of the declared length.
        let _applied = unsafe {
            DwmSetWindowAttribute(
                self.0,
                attribute,
                std::ptr::from_ref(value).cast(),
                size_of::<T>() as u32,
            )
        };
    }

    /// Moves the window to `left`, `top` as the topmost window, as `flags` allow.
    fn place(self, left: i32, top: i32, flags: SET_WINDOW_POS_FLAGS) -> windows::core::Result<()> {
        // SAFETY: `self.0` came from a live window, so it stays a valid handle
        // for as long as the pod exists, and only its position and z-order change.
        unsafe { SetWindowPos(self.0, Some(HWND_TOPMOST), left, top, 0, 0, flags) }
    }

    /// The window's bottom edge, in virtual-screen pixels.
    pub fn bottom(&self) -> Option<i32> {
        self.frame().map(|rect| rect.bottom)
    }

    /// Moves the window so its bottom edge sits at `target_bottom`.
    ///
    /// The pod grows upward from a fixed bottom-right anchor, so a resize must
    /// restore the bottom edge instead of letting the window grow downward. The
    /// top is clamped to the pod's own monitor work area rather than to a fixed
    /// margin, so a monitor left of or above the primary one keeps its negative
    /// origin.
    pub fn anchor_bottom(self, target_bottom: i32) {
        let Some(rect) = self.frame() else {
            return;
        };
        let frame = extent(rect);
        let (left, top) = Self::work_area(&rect)
            .map_or((frame.left, target_bottom - frame.height), |area| {
                anchored_origin(frame, target_bottom, extent(area))
            });
        let _moved = self.place(left, top, SWP_NOSIZE | SWP_NOACTIVATE);
    }

    /// Keeps the pod above other windows without activating it.
    pub fn keep_topmost(self) {
        let _moved = self.place(0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }

    /// Drops the DWM frame, rounding and border so the pod looks frameless.
    pub fn suppress_dwm_frame(self) {
        // SAFETY: reads the extended style of a live window; the value is a
        // plain integer and nothing is dereferenced.
        let style = unsafe { GetWindowLongPtrW(self.0, GWL_EXSTYLE) };
        // SAFETY: writes the adjusted bits back to the same live window.
        let _styled = unsafe {
            SetWindowLongPtrW(
                self.0,
                GWL_EXSTYLE,
                (style & !(WS_EX_TOOLWINDOW.0 as isize)) | WS_EX_APPWINDOW.0 as isize,
            )
        };
        self.drop_dwm_chrome();
    }

    /// Turns the window into a passive speech bubble: frameless, kept out of
    /// the taskbar and never activated by a click, so the docked composer
    /// keeps the keyboard while the bubble appears and moves with the avatar.
    pub fn make_bubble(self) {
        // SAFETY: reads the extended style of a live window; the value is a
        // plain integer and nothing is dereferenced.
        let style = unsafe { GetWindowLongPtrW(self.0, GWL_EXSTYLE) };
        let bubble = (style & !(WS_EX_APPWINDOW.0 as isize))
            | WS_EX_TOOLWINDOW.0 as isize
            | WS_EX_NOACTIVATE.0 as isize;
        if bubble != style {
            // SAFETY: writes the adjusted bits back to the same live window.
            let _styled = unsafe { SetWindowLongPtrW(self.0, GWL_EXSTYLE, bubble) };
        }
        self.drop_dwm_chrome();
    }

    /// Shows the window without activating it, or hides it.
    pub fn set_shown(self, shown: bool) {
        let command = if shown { SW_SHOWNOACTIVATE } else { SW_HIDE };
        // SAFETY: only the visibility of a live window changes. The result is
        // the previous visibility, not an error.
        let _was_visible = unsafe { ShowWindow(self.0, command) };
        if shown {
            self.keep_topmost();
        }
    }

    fn drop_dwm_chrome(self) {
        self.set_attribute(DWMWA_NCRENDERING_POLICY, &DWMNCRP_DISABLED);
        self.set_attribute(DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_DONOTROUND);
        self.set_attribute(DWMWA_BORDER_COLOR, &DWMWA_COLOR_NONE);
    }

    /// Sizes the bubble to `width` x `height` physical pixels and places it
    /// beside the avatar head within the monitor work area. Returns whether
    /// the head lies on the bubble's left half, where its tail then goes.
    ///
    /// The size is set here rather than left to the window's own bounds: a
    /// window created hidden opens at the platform default size.
    pub fn anchor_near(self, [x, y]: [i32; 2], [width, height]: [i32; 2]) -> Option<bool> {
        // SAFETY: the desktop point is passed by value.
        let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
        let area = monitor_info(monitor)?.rcWork;
        let left = if x + 16 + width <= area.right {
            x + 16
        } else {
            x - width - 16
        };
        let left = left.clamp(area.left, (area.right - width).max(area.left));
        let top = (y - height + 48).clamp(area.top, (area.bottom - height).max(area.top));
        // SAFETY: `self.0` is a live window; only its frame and z-order change.
        unsafe {
            SetWindowPos(
                self.0,
                Some(HWND_TOPMOST),
                left,
                top,
                width,
                height,
                SWP_NOACTIVATE,
            )
        }
        .ok()?;
        Some(x <= left + width / 2)
    }
}

/// `rect` as an origin and a size.
fn extent(rect: RECT) -> Rect {
    Rect {
        left: rect.left,
        top: rect.top,
        width: rect.right - rect.left,
        height: rect.bottom - rect.top,
    }
}
