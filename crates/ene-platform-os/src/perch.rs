//! Tracks a foreground window's bounds without exposing window handles to callers.

use crate::windows::{frame_bounds, unlocked};
use ::windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowPlacement, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible, SW_SHOWMAXIMIZED, WINDOWPLACEMENT,
    },
};
use std::num::NonZeroIsize;

#[derive(Clone, Copy, Debug)]
pub struct ForegroundWindow {
    handle: NonZeroIsize,
    process: u32,
    thread: u32,
}

impl ForegroundWindow {
    pub fn current() -> Option<Self> {
        unlocked().ok()?;
        // SAFETY: queries the current foreground HWND from Windows.
        let window = unsafe { GetForegroundWindow() };
        let handle = NonZeroIsize::new(window.0 as isize)?;
        let (process, thread) = owner(window)?;
        (process != std::process::id()).then_some(Self {
            handle,
            process,
            thread,
        })
    }

    /// The visible frame in physical desktop coordinates, while it still belongs to the same application.
    pub fn bounds(self) -> Option<[i32; 4]> {
        let window = HWND(self.handle.get() as *mut _);
        if owner(window)? != (self.process, self.thread) {
            return None;
        }
        // SAFETY: Windows validates the current HWND when reporting its minimized state.
        if unsafe { IsIconic(window) }.as_bool() {
            return None;
        }
        // SAFETY: Windows validates the current HWND when reporting whether it is shown at all.
        if !unsafe { IsWindowVisible(window) }.as_bool() {
            return None;
        }
        if maximized(window) {
            return None;
        }
        let rect = frame_bounds(window)?;
        Some([rect.left, rect.top, rect.right, rect.bottom])
    }
}

/// Whether the window fills the desktop, which leaves no top edge to sit on.
fn maximized(window: HWND) -> bool {
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: `placement` is a live buffer whose `length` is set as the call requires.
    if unsafe { GetWindowPlacement(window, &mut placement) }.is_err() {
        return false;
    }
    placement.showCmd == SW_SHOWMAXIMIZED.0 as u32
}

fn owner(window: HWND) -> Option<(u32, u32)> {
    let mut process = 0;
    // SAFETY: Windows validates the HWND and writes to the live process ID.
    let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    (thread != 0 && process != 0).then_some((process, thread))
}
