//! Overlay window adjustments for the frameless companion pod.
//!
//! Callers get an opaque [`PodWindow`]; no `HWND` or pointer crosses this
//! boundary, so the app crate can forbid `unsafe` entirely.

#![cfg(windows)]

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::{
    Foundation::{HWND, RECT},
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

    /// The window's bottom edge, in virtual-screen pixels.
    pub fn bottom(&self) -> Option<i32> {
        let mut rect = RECT::default();
        // SAFETY: `rect` is a valid, properly aligned `RECT` that
        // `GetWindowRect` only writes to.
        unsafe { GetWindowRect(self.0, &mut rect) }.ok()?;
        Some(rect.bottom)
    }

    /// Moves the window so its bottom edge sits at `target_bottom`.
    ///
    /// The pod grows upward from a fixed bottom-right anchor, so a resize must
    /// restore the bottom edge instead of letting the window grow downward.
    pub fn anchor_bottom(self, target_bottom: i32) {
        let mut rect = RECT::default();
        // SAFETY: `rect` is a valid, properly aligned `RECT` that
        // `GetWindowRect` only writes to.
        if unsafe { GetWindowRect(self.0, &mut rect) }.is_err() {
            return;
        }
        let height = rect.bottom.saturating_sub(rect.top);
        let new_top = (target_bottom - height).max(16);
        // SAFETY: `self.0` came from a live enumeration, so it stays a valid
        // window handle for as long as the pod exists.
        unsafe {
            let _discarded = SetWindowPos(
                self.0,
                Some(HWND_TOPMOST),
                rect.left,
                new_top,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    /// Keeps the pod above other windows without activating it.
    pub fn keep_topmost(self) {
        // SAFETY: `self.0` is a live window handle (see `current`).
        unsafe {
            let _discarded = SetWindowPos(
                self.0,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    /// Drops the DWM frame, rounding and border so the pod looks frameless.
    pub fn suppress_dwm_frame(self) {
        // SAFETY: reads the extended style of a live window; the value is a
        // plain integer and nothing is dereferenced.
        let style = unsafe { GetWindowLongPtrW(self.0, GWL_EXSTYLE) };
        // SAFETY: writes the adjusted bits back to the same live window.
        unsafe {
            SetWindowLongPtrW(
                self.0,
                GWL_EXSTYLE,
                (style & !(WS_EX_TOOLWINDOW.0 as isize)) | WS_EX_APPWINDOW.0 as isize,
            );
        }
        let ncrp: u32 = 1; // DWMNCRP_DISABLED
        let corner: u32 = 1; // DWMWCP_DONOTROUND
        let color: u32 = 0xFFFF_FFFE; // DWMWA_COLOR_NONE
        // SAFETY: `ncrp` is a live local `u32` and the size passed matches it.
        unsafe {
            let _discarded = DwmSetWindowAttribute(
                self.0.0,
                DWMWA_NCRENDERING_POLICY,
                (&raw const ncrp).cast(),
                4,
            );
        }
        // SAFETY: `corner` is a live local `u32` and the size passed matches it.
        unsafe {
            let _discarded = DwmSetWindowAttribute(
                self.0.0,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&raw const corner).cast(),
                4,
            );
        }
        // SAFETY: `color` is a live local `u32` and the size passed matches it.
        unsafe {
            let _discarded =
                DwmSetWindowAttribute(self.0.0, DWMWA_BORDER_COLOR, (&raw const color).cast(), 4);
        }
    }
}

const DWMWA_NCRENDERING_POLICY: u32 = 2;
const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
const DWMWA_BORDER_COLOR: u32 = 34;

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: *mut std::ffi::c_void,
        dw_attribute: u32,
        pv_attribute: *const std::ffi::c_void,
        cb_attribute: u32,
    ) -> i32;
}

impl PodWindow {
    /// Positions the bubble beside the avatar head within the monitor work area.
    pub fn anchor_near(self, [x, y]: [i32; 2]) -> Option<bool> {
        use windows::Win32::{
            Foundation::POINT,
            Graphics::Gdi::{
                GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
            },
        };

        let mut rect = RECT::default();
        // SAFETY: Windows validates the HWND and writes only the live RECT.
        if unsafe { GetWindowRect(self.0, &mut rect) }.is_err() {
            return None;
        }
        // SAFETY: the desktop point is passed by value.
        let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: the monitor comes from Windows and the MONITORINFO buffer is initialized.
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
