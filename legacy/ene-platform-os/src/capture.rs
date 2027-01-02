//! Pictures of the screen the person works on.

#[cfg(not(any(windows, target_os = "linux")))]
mod unavailable;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod x11;

#[cfg(not(any(windows, target_os = "linux")))]
use self::unavailable as native;
#[cfg(windows)]
use self::windows as native;
#[cfg(target_os = "linux")]
use self::x11 as native;

use crate::Bounds;
use anyhow::{Result, ensure};
use image::RgbImage;

pub use native::available;

/// What a picture is taken of: the window in front, and the part of the desktop
/// it is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Front {
    window: u64,
    screen: Bounds,
}

/// A picture of the screen the application in front is on, unless that is ene
/// itself or changes while the picture is taken. This blocks.
pub fn screen_in_front() -> Result<RgbImage> {
    let front = native::front()?;
    let picture = native::capture(front.screen)?;
    ensure!(
        native::front()? == front,
        "another application came to the front"
    );
    Ok(picture)
}
