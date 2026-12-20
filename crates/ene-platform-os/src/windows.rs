use ::windows::Win32::{
    Foundation::{HANDLE, HWND, LPARAM, POINT, RECT},
    Graphics::{
        Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
        Gdi::{GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromWindow},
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
        Shell::{
            QUERY_USER_NOTIFICATION_STATE, QUNS_NOT_PRESENT, QUNS_PRESENTATION_MODE,
            QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
        },
        WindowsAndMessaging::{
            EnumWindows, GUITHREADINFO, GWL_EXSTYLE, GetCursorPos, GetForegroundWindow,
            GetGUIThreadInfo, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId,
            IsWindowVisible, SetWindowLongPtrW, WS_EX_NOACTIVATE,
        },
    },
};
use anyhow::{Context, Result, ensure};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

#[derive(Debug)]
pub struct ForegroundMonitor {
    pub focus: u64,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub input_tick: u32,
}

struct Dpi(DPI_AWARENESS_CONTEXT);

impl Drop for Dpi {
    fn drop(&mut self) {
        // SAFETY: restores the value returned for this thread.
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}

pub fn physical<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    // SAFETY: changes only the calling thread's DPI context.
    let prior = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    ensure!(
        !prior.is_invalid(),
        "cannot enter physical desktop coordinates"
    );
    let _restore = Dpi(prior);
    f()
}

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

/// The bounds and work area of `monitor`, or `None` when there is no such monitor.
pub(crate) fn monitor_info(monitor: HMONITOR) -> Option<MONITORINFO> {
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
        .then_some(info)
}

/// The visible frame of a window in physical desktop coordinates.
///
/// `GetWindowRect` includes the invisible resize border DWM draws around a
/// window, which puts a maximized window a few pixels outside its monitor. The
/// extended frame bounds are what the user sees, so coverage tests use them.
pub(crate) fn frame_bounds(window: HWND) -> Option<RECT> {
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
    if queried.is_ok() && rect.left < rect.right && rect.top < rect.bottom {
        return Some(rect);
    }
    let mut fallback = RECT::default();
    // SAFETY: Windows validates the HWND and writes only to the live rectangle.
    unsafe { GetWindowRect(window, &mut fallback) }.ok()?;
    (fallback.left < fallback.right && fallback.top < fallback.bottom).then_some(fallback)
}

pub(crate) fn ensure_not_self_window(hwnd: HWND) -> Result<()> {
    if hwnd.is_invalid() {
        return Ok(());
    }
    let mut pid = 0;
    // SAFETY: Windows validates HWND values and writes to the live pid output buffer.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    ensure!(pid != std::process::id(), "cannot automate Ene itself");
    Ok(())
}

/// Every visible top-level window of this process.
///
/// The avatar floats above every application and keeps moving, so anything that
/// has to take, leave out or give way to what ene itself shows starts here.
pub(crate) fn own_windows() -> Vec<HWND> {
    unsafe extern "system" fn collect(window: HWND, list: LPARAM) -> ::windows::core::BOOL {
        let mut pid = 0;
        // SAFETY: Windows passes a live HWND; `pid` is a live output buffer.
        unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        // SAFETY: Windows validates the HWND it passed.
        if pid == std::process::id() && unsafe { IsWindowVisible(window) }.as_bool() {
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

pub fn foreground_monitor() -> Result<ForegroundMonitor> {
    unlocked()?;
    // SAFETY: queries the current foreground HWND from Windows.
    let window = unsafe { GetForegroundWindow() };
    ensure!(!window.is_invalid(), "no focused application");
    // SAFETY: `window` is a valid HWND returned by GetForegroundWindow.
    let display = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONULL) };
    let info = monitor_info(display).context("foreground monitor unavailable")?;
    let mut pid = 0;
    // SAFETY: `window` is a valid HWND and `pid` is a live output buffer.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    let _process =
        crate::sensor::process_name(pid).context("focused application is unavailable")?;
    ensure!(pid != std::process::id(), "cannot automate Ene itself");
    Ok(ForegroundMonitor {
        focus: window.0 as usize as u64,
        x: info.rcMonitor.left,
        y: info.rcMonitor.top,
        width: info.rcMonitor.right.abs_diff(info.rcMonitor.left),
        height: info.rcMonitor.bottom.abs_diff(info.rcMonitor.top),
        input_tick: crate::sensor::last_input_tick().context("last user input unavailable")?,
    })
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

pub fn set_non_activating(window: &impl HasWindowHandle) {
    let Some(hwnd) = hwnd(window) else {
        return;
    };
    let mut pid = 0;
    // SAFETY: Windows validates HWND values. The process ID is a live output buffer.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid != std::process::id() {
        return;
    }
    // SAFETY: HWND denotes a window in this process.
    let flags = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    let needed = flags | WS_EX_NOACTIVATE.0;
    if needed != flags {
        // SAFETY: HWND denotes a window in this process and only WS_EX_NOACTIVATE is updated.
        unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, needed as isize) };
    }
}

pub fn has_pointer_capture(window: &impl HasWindowHandle) -> bool {
    let Some(hwnd) = hwnd(window) else {
        return false;
    };
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: Windows validates HWND values.
    let thread = unsafe { GetWindowThreadProcessId(hwnd, None) };
    if thread == 0 {
        return false;
    }
    // SAFETY: GUITHREADINFO is live and initialized with its size.
    unsafe { GetGUIThreadInfo(thread, &mut info) }.is_ok() && info.hwndCapture == hwnd
}

pub(crate) mod messages;

/// Stops the overlay while the shell reports a quiet desktop, or a visible
/// application covers the whole monitor.
pub fn avatar_obscured() -> bool {
    if unlocked().is_err() {
        return true;
    }
    // SAFETY: reads the shell's current notification state; the call borrows nothing.
    let state = unsafe { SHQueryUserNotificationState() };
    if state.is_ok_and(quiet) {
        return true;
    }
    // SAFETY: queries the foreground HWND from Windows.
    let window = unsafe { GetForegroundWindow() };
    if window.is_invalid() || ensure_not_self_window(window).is_err() {
        return false;
    }
    // SAFETY: reports the visibility bit of a HWND returned by Windows.
    if !unsafe { IsWindowVisible(window) }.as_bool() {
        return false;
    }
    // SAFETY: requests the monitor for the foreground HWND returned by Windows.
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONULL) };
    let Some(info) = monitor_info(monitor) else {
        return false;
    };
    let area = info.rcMonitor;
    frame_bounds(window).is_some_and(|frame| {
        frame.left <= area.left
            && frame.top <= area.top
            && frame.right >= area.right
            && frame.bottom >= area.bottom
    })
}

/// Whether the shell is in a state where nothing should be drawn on top.
///
/// `QUNS_BUSY` is left out: the shell reports it for any topmost window that
/// covers a monitor, which includes the avatar overlay itself, so it would
/// hide the avatar for as long as it is shown. A full-screen application in
/// the foreground is still caught by the frame check in `avatar_obscured`.
fn quiet(state: QUERY_USER_NOTIFICATION_STATE) -> bool {
    state == QUNS_NOT_PRESENT
        || state == QUNS_RUNNING_D3D_FULL_SCREEN
        || state == QUNS_PRESENTATION_MODE
}

#[cfg(test)]
mod quiet_tests {
    use super::quiet;
    use ::windows::Win32::UI::Shell::{
        QUNS_ACCEPTS_NOTIFICATIONS, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
    };

    #[test]
    fn the_overlay_does_not_hide_itself_behind_its_own_busy_state() {
        // The avatar overlay is a topmost monitor-sized window, so the shell
        // reports BUSY whenever it is shown.
        assert!(!quiet(QUNS_BUSY));
        assert!(!quiet(QUNS_ACCEPTS_NOTIFICATIONS));
        assert!(quiet(QUNS_RUNNING_D3D_FULL_SCREEN));
        assert!(quiet(QUNS_PRESENTATION_MODE));
    }
}
