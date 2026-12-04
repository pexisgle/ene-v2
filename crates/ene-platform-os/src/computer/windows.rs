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
    let pixels = monitor.capture_image()?;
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
