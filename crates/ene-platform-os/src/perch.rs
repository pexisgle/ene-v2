//! Tracks a foreground window's bounds without exposing window handles to callers.

use crate::windows;
use ::windows::Win32::{
    Foundation::{HWND, RECT},
    UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic,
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
        windows::unlocked().ok()?;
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
        // SAFETY: Windows validates the current HWND when checking its window state.
        if unsafe { IsIconic(window) }.as_bool() {
            return None;
        }
        let mut rect = RECT::default();
        // SAFETY: Windows validates the HWND and writes only to the live rectangle.
        unsafe { GetWindowRect(window, &mut rect) }.ok()?;
        (rect.left < rect.right && rect.top < rect.bottom).then_some([
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
        ])
    }
}

fn owner(window: HWND) -> Option<(u32, u32)> {
    let mut process = 0;
    // SAFETY: Windows validates the HWND and writes to the live process ID.
    let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    (thread != 0 && process != 0).then_some((process, thread))
}
