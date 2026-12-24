//! The window in front of a Windows desktop.

use super::{Observation, Window};
use crate::windows::{Monitor, Owner, foreground, frame_bounds, is_visible, owner, unlocked};
use ::windows::{
    Win32::{
        Foundation::HWND,
        System::Threading::{
            OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
        UI::{
            Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
            Shell::{
                QUERY_USER_NOTIFICATION_STATE, QUNS_NOT_PRESENT, QUNS_PRESENTATION_MODE,
                QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
            },
            WindowsAndMessaging::{GetWindowTextLengthW, GetWindowTextW},
        },
    },
    core::{Owned, PWSTR},
};

/// The longest executable path Windows documents for an image name.
const MAX_IMAGE_PATH: u32 = 0x8000;

/// Windows is asked anew each time, so there is nothing to keep.
#[derive(Debug)]
pub struct Observer(());

impl Observer {
    pub fn open() -> Option<Self> {
        Some(Self(()))
    }

    pub fn observe(&mut self) -> Observation {
        if unlocked().is_err() {
            return Observation::default();
        }
        Observation {
            window: window(),
            idle_seconds: idle_seconds(),
        }
    }

    /// Whether characters would be in the way: the shell asks for quiet, or an
    /// application covers a whole monitor.
    pub fn covered(&mut self) -> bool {
        // SAFETY: reads the shell's current notification state; the call borrows nothing.
        if unsafe { SHQueryUserNotificationState() }.is_ok_and(quiet) {
            return true;
        }
        foreground()
            .filter(|window| is_visible(*window) && !owner(*window).is_some_and(Owner::is_ene))
            .and_then(|window| Some((frame_bounds(window)?, Monitor::of(window)?)))
            .is_some_and(|(frame, monitor)| frame.covers(monitor.whole))
    }
}

/// Whether the shell is in a state where nothing should be drawn on top.
///
/// `QUNS_BUSY` is left out: the shell reports it for any topmost window that
/// covers a monitor, which includes the avatar overlay itself, so it would
/// hide the avatar for as long as it is shown. A full-screen application in
/// the foreground is still caught by the frame check in [`Observer::covered`].
fn quiet(state: QUERY_USER_NOTIFICATION_STATE) -> bool {
    state == QUNS_NOT_PRESENT
        || state == QUNS_RUNNING_D3D_FULL_SCREEN
        || state == QUNS_PRESENTATION_MODE
}

fn window() -> Option<Window> {
    let window = foreground()?;
    let app_id = owner(window).and_then(|owner| process_name(owner.process));
    Window::described(window_title(window), app_id.unwrap_or_default())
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
    buffer.truncate(usize::try_from(written).unwrap_or(0));
    String::from_utf16_lossy(&buffer)
}

/// The executable's file name, which is the app id a rule matches on.
fn process_name(pid: u32) -> Option<String> {
    // SAFETY: opens a query-only handle to the given pid; no memory is
    // borrowed and a failure is returned rather than used.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    // SAFETY: the successful OpenProcess call transferred ownership.
    let handle = unsafe { Owned::new(handle) };
    let mut path = vec![0u16; MAX_IMAGE_PATH as usize];
    let mut length = MAX_IMAGE_PATH;
    // SAFETY: `path` is live and its capacity is passed in `length`, which the
    // call updates to what it wrote.
    unsafe {
        QueryFullProcessImageNameW(
            *handle,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut length,
        )
    }
    .ok()?;
    let path = String::from_utf16_lossy(&path[..length as usize]);
    path.rsplit('\\').next().map(ToOwned::to_owned)
}

fn idle_seconds() -> Option<u64> {
    let mut last = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `last` is a live `LASTINPUTINFO` whose `cbSize` is set, which is
    // the contract the call documents.
    if !unsafe { GetLastInputInfo(&mut last) }.as_bool() {
        return None;
    }
    // SAFETY: reads the system tick counter; takes no pointer.
    let now = unsafe { ::windows::Win32::System::SystemInformation::GetTickCount() };
    Some(u64::from(now.wrapping_sub(last.dwTime)) / 1000)
}

#[cfg(test)]
mod tests {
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
