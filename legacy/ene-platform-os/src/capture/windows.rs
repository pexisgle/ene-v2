//! Pictures of a Windows monitor.

use super::{Bounds, Front, RgbImage};
use crate::windows::{Monitor, foreground, own_windows, owner, physical, unlocked};
use ::windows::Win32::{
    Foundation::HWND,
    Graphics::Dwm::DwmFlush,
    UI::WindowsAndMessaging::{
        GetWindowDisplayAffinity, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
    },
};
use anyhow::{Context as _, Result, ensure};

pub fn available() -> bool {
    true
}

pub(super) fn front() -> Result<Front> {
    unlocked()?;
    let window = foreground().context("no application is in front")?;
    let owner = owner(window).context("no application is in front")?;
    ensure!(!owner.is_ene(), "ene itself is in front");
    let monitor = physical(|| Monitor::of(window).context("no monitor shows the window"))?;
    Ok(Front {
        window: window.0 as usize as u64,
        screen: monitor.whole,
    })
}

pub(super) fn capture(screen: Bounds) -> Result<RgbImage> {
    let pixels = physical(|| {
        let monitor = xcap::Monitor::from_point(screen.x, screen.y)?;
        let _hidden = OwnWindowsHidden::new();
        Ok(monitor.capture_image()?)
    })?;
    ensure!(
        pixels.dimensions() == (screen.width, screen.height),
        "the monitor changed"
    );
    Ok(image::DynamicImage::ImageRgba8(pixels).into_rgb8())
}

/// Keeps this process's own windows out of a picture while it lives: the avatar
/// floats over every application, and the picture is of what the person sees
/// beside it.
struct OwnWindowsHidden(Vec<HWND>);

impl OwnWindowsHidden {
    fn new() -> Self {
        let hidden: Vec<HWND> = own_windows()
            .into_iter()
            .filter(|window| {
                let mut affinity = 0;
                // SAFETY: the HWND belongs to this process; `affinity` is a
                // live output buffer.
                let plain = unsafe { GetWindowDisplayAffinity(*window, &mut affinity) }.is_ok()
                    && affinity == WDA_NONE.0;
                // SAFETY: only this process's own top-level windows are changed.
                plain
                    && unsafe { SetWindowDisplayAffinity(*window, WDA_EXCLUDEFROMCAPTURE) }.is_ok()
            })
            .collect();
        if !hidden.is_empty() {
            // The change takes effect at the next composition.
            // SAFETY: takes no arguments and waits for the desktop compositor.
            let _flushed = unsafe { DwmFlush() };
        }
        Self(hidden)
    }
}

impl Drop for OwnWindowsHidden {
    fn drop(&mut self) {
        for window in &self.0 {
            // SAFETY: restores this process's own window to the affinity it had.
            let _restored = unsafe { SetWindowDisplayAffinity(*window, WDA_NONE) };
        }
    }
}
