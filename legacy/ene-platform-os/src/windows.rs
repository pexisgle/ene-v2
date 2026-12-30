//! What Windows says about windows, monitors and the session, as plain values.

use crate::Bounds;
use ::windows::Win32::{
    Foundation::{HANDLE, HWND, LPARAM, POINT, RECT},
    Graphics::{
        Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
        Gdi::{
            GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
            MonitorFromWindow,
        },
    },
    System::StationsAndDesktops::{
        DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop,
        UOI_NAME,
    },
    UI::{
        HiDpi::{
            DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            SetThreadDpiAwarenessContext,
        },
        WindowsAndMessaging::{
            EnumWindows, GWL_EXSTYLE, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW,
            GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible, SetWindowLongPtrW,
            WINDOW_EX_STYLE,
        },
    },
};
use anyhow::{Result, ensure};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

pub(crate) mod messages;

struct Dpi(DPI_AWARENESS_CONTEXT);

impl Drop for Dpi {
    fn drop(&mut self) {
        // SAFETY: restores the value returned for this thread.
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}

/// Runs `f` where every coordinate is a physical pixel.
pub(crate) fn physical<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    // SAFETY: changes only the calling thread's DPI context.
    let prior = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    ensure!(
        !prior.is_invalid(),
        "cannot enter physical desktop coordinates"
    );
    let _restore = Dpi(prior);
    f()
}

/// Fails while the screen is locked, or another secure desktop is shown.
pub(crate) fn unlocked() -> Result<()> {
    // SAFETY: the read-only desktop handle is owned after successful return.
    let handle = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)? };
    // SAFETY: this handle was newly allocated by OpenInputDesktop.
    let handle = unsafe { ::windows::core::Owned::new(handle) };
    let mut name = [0u16; 64];
    // SAFETY: the size is the capacity in bytes of the writable UTF-16 buffer.
    unsafe {
        GetUserObjectInformationW(
            HANDLE(handle.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        )?;
    }
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    ensure!(
        String::from_utf16_lossy(&name[..end]).eq_ignore_ascii_case("default"),
        "screen is locked"
    );
    Ok(())
}

/// One monitor of the virtual screen.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Monitor {
    pub(crate) whole: Bounds,
    /// What the taskbar and docked bars leave free.
    pub(crate) work: Bounds,
}

impl Monitor {
    /// The monitor that shows most of `window`, or the nearest when none does.
    pub(crate) fn of(window: HWND) -> Option<Self> {
        // SAFETY: Windows validates the HWND.
        Self::read(unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) })
    }

    /// The monitor nearest to a point of the virtual screen.
    pub(crate) fn near((x, y): (i32, i32)) -> Option<Self> {
        // SAFETY: the point is passed by value.
        Self::read(unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) })
    }

    fn read(monitor: HMONITOR) -> Option<Self> {
        if monitor.is_invalid() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `monitor` came from Windows and `info` is a live MONITORINFO with cbSize set.
        unsafe { GetMonitorInfoW(monitor, &mut info) }
            .as_bool()
            .then(|| Self {
                whole: info.rcMonitor.into(),
                work: info.rcWork.into(),
            })
    }
}

/// Whose window it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Owner {
    pub(crate) process: u32,
    pub(crate) thread: u32,
}

impl Owner {
    pub(crate) fn is_ene(self) -> bool {
        self.process == std::process::id()
    }
}

/// Whose window it is, or `None` when there is no such window any more.
pub(crate) fn owner(window: HWND) -> Option<Owner> {
    let mut process = 0;
    // SAFETY: Windows validates the HWND and writes to the live process id.
    let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    (thread != 0 && process != 0).then_some(Owner { process, thread })
}

/// The window Windows calls the foreground one, which may be minimised.
pub(crate) fn foreground() -> Option<HWND> {
    // SAFETY: reads the foreground window; nothing is dereferenced.
    let window = unsafe { GetForegroundWindow() };
    (!window.is_invalid()).then_some(window)
}

pub(crate) fn is_visible(window: HWND) -> bool {
    // SAFETY: Windows validates the HWND.
    unsafe { IsWindowVisible(window) }.as_bool()
}

pub(crate) fn is_minimised(window: HWND) -> bool {
    // SAFETY: Windows validates the HWND.
    unsafe { IsIconic(window) }.as_bool()
}

/// The visible frame of a window in physical desktop coordinates.
///
/// `GetWindowRect` includes the invisible resize border DWM draws around a
/// window, which puts a maximized window a few pixels outside its monitor. The
/// extended frame bounds are what the user sees, so coverage tests use them.
pub(crate) fn frame_bounds(window: HWND) -> Option<Bounds> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a live `RECT` whose size is passed as the buffer length.
    let queried = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
    };
    queried
        .is_ok()
        .then(|| rect.into())
        .filter(|frame: &Bounds| !frame.is_empty())
        .or_else(|| window_bounds(window))
}

/// The outer rectangle of a window, in the coordinates `SetWindowPos` takes.
pub(crate) fn window_bounds(window: HWND) -> Option<Bounds> {
    let mut rect = RECT::default();
    // SAFETY: Windows validates the HWND and writes only to the live rectangle.
    unsafe { GetWindowRect(window, &mut rect) }.ok()?;
    Some(rect.into()).filter(|frame: &Bounds| !frame.is_empty())
}

/// Sets and clears bits of a window's extended style. A window that already
/// looks that way is left alone.
pub(crate) fn restyle(window: HWND, set: WINDOW_EX_STYLE, clear: WINDOW_EX_STYLE) {
    // SAFETY: Windows validates the HWND; the style is a plain integer.
    let before = WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32);
    let after = (before | set) & !clear;
    if after != before {
        // SAFETY: only the style bits above change.
        let _before = unsafe { SetWindowLongPtrW(window, GWL_EXSTYLE, after.0 as isize) };
    }
}

/// Every visible top-level window of this process.
///
/// The avatar floats above every application and keeps moving, so anything that
/// has to take, leave out or give way to what ene itself shows starts here.
pub(crate) fn own_windows() -> Vec<HWND> {
    unsafe extern "system" fn collect(window: HWND, list: LPARAM) -> ::windows::core::BOOL {
        if owner(window).is_some_and(Owner::is_ene) && is_visible(window) {
            // SAFETY: `list` is the `Vec` `own_windows` passes below, alive for
            // the whole enumeration and touched by nothing else meanwhile.
            unsafe { &mut *(list.0 as *mut Vec<HWND>) }.push(window);
        }
        true.into()
    }
    let mut found: Vec<HWND> = Vec::new();
    // SAFETY: the callback only reads its HWND and pushes onto `found`, which
    // outlives the call.
    let _listed = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut found as isize)) };
    found
}

pub fn cursor_position() -> Option<(i32, i32)> {
    let mut point = POINT::default();
    // SAFETY: the call writes into a live POINT.
    unsafe { GetCursorPos(&mut point) }.ok()?;
    Some((point.x, point.y))
}

/// The `HWND` behind a window, or `None` when it is not a Win32 window.
pub(crate) fn hwnd(window: &impl HasWindowHandle) -> Option<HWND> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(raw) => Some(HWND(raw.hwnd.get() as *mut _)),
        _ => None,
    }
}
