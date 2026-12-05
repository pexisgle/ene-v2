//! What the OS reports about the foreground window and user activity.
//!
//! Exposes plain data only; no handle or pointer crosses this boundary.

use crate::{Observation, ObservedWindow, Window};
use windows::Win32::{
    Foundation::{HWND, MAX_PATH},
    System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    },
    UI::{
        Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
        WindowsAndMessaging::{
            GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
        },
    },
};

/// The longest executable path Windows documents for an image name.
const MAX_IMAGE_PATH: usize = 0x8000;

pub fn observe() -> Observation {
    if crate::windows::unlocked().is_err() {
        return Observation::default();
    }
    Observation {
        window: foreground(),
        idle_seconds: idle_seconds(),
    }
}

/// The foreground window's title and process name. Either may be empty:
/// a window the OS will not describe is reported as it is, not guessed.
fn foreground() -> ObservedWindow {
    // SAFETY: reads the foreground window handle; no pointer is involved and
    // an absent window is reported as such.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd == HWND::default() {
        return ObservedWindow::Empty;
    }
    let title = window_title(hwnd);
    let mut pid = 0u32;
    // SAFETY: writes the owning process id into a live local; the window came
    // from the query above.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    let app_id = process_name(pid).unwrap_or_default();
    if title.is_empty() && app_id.is_empty() {
        return ObservedWindow::Unavailable;
    }
    ObservedWindow::Window(Window { title, app_id })
}

/// A window's title, read at the length the window reports.
///
/// A fixed `MAX_PATH` buffer would drop the distinguishing tail of a long
/// title, so the buffer is sized from the window itself.
fn window_title(window: HWND) -> String {
    // SAFETY: reports the title length of a HWND that the caller got from Windows.
    let length = unsafe { GetWindowTextLengthW(window) };
    if length <= 0 {
        return String::new();
    }
    let mut buffer = vec![0u16; length as usize + 1];
    // SAFETY: `buffer` is a live buffer with room for the title and its terminator.
    let written = unsafe { GetWindowTextW(window, &mut buffer) };
    let end = match usize::try_from(written) {
        Ok(written) => written.min(buffer.len()),
        Err(_) => 0,
    };
    String::from_utf16_lossy(&buffer[..end])
}

/// The executable's file name, which is the app id a rule matches on.
pub(crate) fn process_name(pid: u32) -> Option<String> {
    // SAFETY: opens a query-only handle to the given pid; no memory is
    // borrowed and a failure is returned rather than used.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    // SAFETY: the successful OpenProcess call transferred ownership.
    let handle = unsafe { windows::core::Owned::new(handle) };
    let mut buffer = vec![0u16; MAX_PATH as usize];
    loop {
        let mut size = u32::try_from(buffer.len()).ok()?;
        // SAFETY: `buffer` is live and its capacity is passed in `size`, which
        // the call updates to what it wrote.
        let query = unsafe {
            QueryFullProcessImageNameW(
                *handle,
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(buffer.as_mut_ptr()),
                &mut size,
            )
        };
        if query.is_ok() {
            let path = String::from_utf16_lossy(&buffer[..size as usize]);
            return path.rsplit(['\\', '/']).next().map(ToOwned::to_owned);
        }
        if buffer.len() >= MAX_IMAGE_PATH {
            return None;
        }
        let needed = usize::try_from(size).ok()?.max(buffer.len() * 2);
        buffer.resize(needed.min(MAX_IMAGE_PATH), 0);
    }
}

pub(crate) fn last_input_tick() -> Option<u32> {
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `info` is a live `LASTINPUTINFO` whose `cbSize` is set, which is
    // the contract the call documents.
    unsafe { GetLastInputInfo(&mut info) }
        .as_bool()
        .then_some(info.dwTime)
}

fn idle_seconds() -> Option<u64> {
    let last_input = last_input_tick()?;
    // SAFETY: reads the system tick counter; takes no pointer.
    let now = unsafe { windows::Win32::System::SystemInformation::GetTickCount() };
    Some(u64::from(now.wrapping_sub(last_input)) / 1000)
}
