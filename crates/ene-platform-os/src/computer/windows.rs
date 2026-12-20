use super::*;
pub(super) use crate::windows::physical;
use anyhow::ensure;

pub(super) fn desktop() -> Result<Desktop> {
    let native = crate::windows::foreground_monitor()?;
    Ok(Desktop {
        focus: native.focus,
        region: Bounds {
            x: native.x,
            y: native.y,
            width: native.width,
            height: native.height,
        },
        activity: None,
        tick: Some(native.input_tick),
    })
}

pub(super) fn capture(region: Bounds) -> Result<RgbImage> {
    let monitor = xcap::Monitor::from_point(region.x, region.y)?;
    let pixels = {
        let _hidden = OwnWindowsHidden::new();
        monitor.capture_image()?
    };
    ensure!(
        pixels.dimensions() == (region.width, region.height),
        "foreground monitor changed"
    );
    Ok(image::DynamicImage::ImageRgba8(pixels).into_rgb8())
}

/// Keeps this process's own windows out of a capture while it lives.
///
/// The avatar floats over every application and keeps moving, so a frame that
/// held it would show the work model Ene instead of the target, and the frame
/// checked again after an approval would never match the one captured before.
struct OwnWindowsHidden(Vec<::windows::Win32::Foundation::HWND>);

impl OwnWindowsHidden {
    fn new() -> Self {
        use ::windows::Win32::{
            Graphics::Dwm::DwmFlush,
            UI::WindowsAndMessaging::{
                GetWindowDisplayAffinity, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
                WDA_NONE,
            },
        };
        let hidden: Vec<::windows::Win32::Foundation::HWND> = crate::windows::own_windows()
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
        use ::windows::Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_NONE};
        for window in &self.0 {
            // SAFETY: restores this process's own window to the affinity it had.
            let _restored = unsafe { SetWindowDisplayAffinity(*window, WDA_NONE) };
        }
    }
}
