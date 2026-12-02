//! Overlay window adjustments for the frameless companion pod.
//!
//! Callers get an opaque [`PodWindow`]; no `HWND` or pointer crosses this
//! boundary, so the app crate can forbid `unsafe` entirely.

#![cfg(windows)]

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::{
        Dwm::{
            DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_NCRENDERING_POLICY,
            DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWINDOWATTRIBUTE,
            DwmSetWindowAttribute,
        },
        Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
            MonitorFromRect,
        },
    },
    UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, GetWindowRect, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SetWindowLongPtrW, SetWindowPos, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    },
};

/// A found pod window. Holding one borrows nothing; the OS owns the window.
#[derive(Clone, Copy, Debug)]
pub struct PodWindow(HWND);

impl PodWindow {
    pub fn for_window(window: &impl HasWindowHandle) -> Option<Self> {
        match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(raw) => Some(Self(HWND(raw.hwnd.get() as *mut _))),
            _ => None,
        }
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
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: the monitor came from Windows and `info` is initialized with its size.
        if monitor.is_invalid() || !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return None;
        }
        Some(info.rcWork)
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
        let (left, top) = anchored_origin(rect, target_bottom, Self::work_area(&rect));
        // SAFETY: `self.0` came from a live window, so it stays a valid handle
        // for as long as the pod exists, and only its position changes.
        let _moved = unsafe {
            SetWindowPos(
                self.0,
                Some(HWND_TOPMOST),
                left,
                top,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
    }

    /// Keeps the pod above other windows without activating it.
    pub fn keep_topmost(self) {
        // SAFETY: `self.0` is a live window handle (see `for_window`).
        let _moved = unsafe {
            SetWindowPos(
                self.0,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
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
        self.set_attribute(DWMWA_NCRENDERING_POLICY, &DWMNCRP_DISABLED);
        self.set_attribute(DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_DONOTROUND);
        self.set_attribute(DWMWA_BORDER_COLOR, &DWMWA_COLOR_NONE);
    }

    /// Positions the bubble beside the avatar head within the monitor work area.
    pub fn anchor_near(self, [x, y]: [i32; 2]) -> Option<bool> {
        let rect = self.frame()?;
        // SAFETY: the desktop point is passed by value.
        let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: the monitor came from Windows and the MONITORINFO buffer is initialized.
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return None;
        }
        let area = info.rcWork;
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        let left = if x + 16 + width <= area.right {
            x + 16
        } else {
            x - width - 16
        };
        let left = left.clamp(area.left, (area.right - width).max(area.left));
        let top = (y - height + 48).clamp(area.top, (area.bottom - height).max(area.top));
        // SAFETY: this only changes the position of the live pod window.
        unsafe {
            SetWindowPos(
                self.0,
                Some(HWND_TOPMOST),
                left,
                top,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE,
            )
        }
        .ok()?;
        Some(x <= left + width / 2)
    }
}

fn anchored_origin(frame: RECT, bottom: i32, area: Option<RECT>) -> (i32, i32) {
    let width = frame.right - frame.left;
    let height = frame.bottom - frame.top;
    let top = bottom - height;
    area.map_or((frame.left, top), |area| {
        (
            frame
                .left
                .clamp(area.left, (area.right - width).max(area.left)),
            top.clamp(area.top, (area.bottom - height).max(area.top)),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growing_pod_keeps_its_bottom_and_fits_the_work_area() {
        let frame = RECT {
            left: -470,
            top: 780,
            right: -10,
            bottom: 1356,
        };
        let area = RECT {
            left: -1920,
            top: 0,
            right: -30,
            bottom: 1040,
        };
        assert_eq!(anchored_origin(frame, 1016, Some(area)), (-490, 440));
        assert_eq!(anchored_origin(frame, 350, Some(area)), (-490, 0));
    }
}
