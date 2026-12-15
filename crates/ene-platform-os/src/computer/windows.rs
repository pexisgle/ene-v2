use super::*;
pub(super) use crate::windows::physical;
use anyhow::{Context as _, ensure};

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

pub(super) fn send(
    action: &Input,
    coordinates: Option<(i32, i32)>,
    desktop: Desktop,
    permitted: &impl Fn() -> bool,
) -> Result<()> {
    crate::windows::input::apply_input(
        desktop.focus,
        desktop.tick.context("input activity unavailable")?,
        action,
        coordinates,
        permitted,
    )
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
            Foundation::{HWND, LPARAM},
            Graphics::Dwm::DwmFlush,
            UI::WindowsAndMessaging::{
                EnumWindows, GetWindowDisplayAffinity, GetWindowThreadProcessId, IsWindowVisible,
                SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
            },
        };
        unsafe extern "system" fn collect(window: HWND, list: LPARAM) -> ::windows::core::BOOL {
            let mut pid = 0;
            // SAFETY: Windows passes a live HWND; `pid` is a live output buffer.
            unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
            // SAFETY: Windows validates the HWND it passed.
            if pid == std::process::id() && unsafe { IsWindowVisible(window) }.as_bool() {
                // SAFETY: `list` is the `Vec` `new` passes below, alive for the
                // whole enumeration and touched by nothing else meanwhile.
                unsafe { &mut *(list.0 as *mut Vec<HWND>) }.push(window);
            }
            true.into()
        }
        let mut found: Vec<HWND> = Vec::new();
        // SAFETY: the callback only reads its HWND and pushes onto `found`,
        // which outlives the call.
        let _listed = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut found as isize)) };
        let hidden: Vec<HWND> = found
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
