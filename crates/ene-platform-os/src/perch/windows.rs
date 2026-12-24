//! Follows a window of another application, for an avatar that sits on it.

use crate::{
    Bounds,
    windows::{Owner, foreground, frame_bounds, is_minimised, is_visible, owner, unlocked},
};
use ::windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{GetWindowPlacement, SW_SHOWMAXIMIZED, WINDOWPLACEMENT},
};

/// The window that was in front when it was asked for.
#[derive(Clone, Copy, Debug)]
pub struct ForegroundWindow {
    window: HWND,
    /// Windows reuses the number of a closed window, so a window that belongs
    /// to someone else by now is not the one the avatar sat down on.
    owner: Owner,
}

impl ForegroundWindow {
    pub fn current() -> Option<Self> {
        unlocked().ok()?;
        let window = foreground()?;
        let owner = owner(window)?;
        (!owner.is_ene()).then_some(Self { window, owner })
    }

    /// The visible frame in physical desktop coordinates, or `None` when there
    /// is no top edge to sit on any more.
    pub fn bounds(self) -> Option<Bounds> {
        let seated = owner(self.window) == Some(self.owner)
            && is_visible(self.window)
            && !is_minimised(self.window)
            && !is_maximized(self.window);
        seated.then(|| frame_bounds(self.window)).flatten()
    }
}

fn is_maximized(window: HWND) -> bool {
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: `placement` is a live buffer whose `length` is set as the call requires.
    unsafe { GetWindowPlacement(window, &mut placement) }.is_ok()
        && placement.showCmd == SW_SHOWMAXIMIZED.0 as u32
}
