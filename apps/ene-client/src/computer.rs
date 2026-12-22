//! The screen the eyes may read, and the frames any capability may return.
//!
//! Driving other applications is the computer-use plugin's job; this module
//! keeps only the capture the eyes use, which runs without a share dialog.

pub(crate) use ene_platform_os::computer::{UncertainInput, automatic_capture_available};

use anyhow::{Result, ensure};
use ene_platform_os::computer::{self as native, Desktop};
use ene_rpc as w;
use image::RgbImage;
use std::time::Duration;

/// Captures only on platforms that can observe without opening a share dialog.
pub(crate) async fn observe_frame() -> Option<w::ScreenFrame> {
    if !automatic_capture_available() {
        return None;
    }
    tokio::task::spawn_blocking(|| native::physical(capture))
        .await
        .ok()?
        .ok()
}

fn capture() -> Result<w::ScreenFrame> {
    let desktop = current(native::desktop)?;
    let pixels = native::capture(desktop.region)?;
    ensure!(
        desktop.matches(native::desktop()?),
        "desktop changed while capturing"
    );
    encode(pixels)
}

pub(crate) fn encode(pixels: RgbImage) -> Result<w::ScreenFrame> {
    let image = ene_workspace::tools::encode_image(pixels)?;
    Ok(w::ScreenFrame {
        id: crate::network::id(),
        width: image.width,
        height: image.height,
        jpeg: image.jpeg,
        ..Default::default()
    })
}

/// Reads the desktop, waiting a moment while another application comes to the
/// front or the screen stays locked.
fn current(mut read: impl FnMut() -> Result<Desktop>) -> Result<Desktop> {
    let until = std::time::Instant::now() + Duration::from_secs(4);
    loop {
        if let Ok(desktop) = read() {
            return Ok(desktop);
        }
        ensure!(
            std::time::Instant::now() < until,
            "the captured application is not focused"
        );
        std::thread::sleep(Duration::from_millis(125));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_desktop_is_read_once_it_answers() {
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            Ok(Desktop {
                focus: 1,
                region: native::Bounds {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                activity: None,
                tick: None,
            })
        };
        let desktop = current(read).expect("a readable desktop");
        assert_eq!(desktop.focus, 1);
        assert_eq!(reads.get(), 1, "one reading is enough when it answers");
    }

    #[test]
    fn a_frame_keeps_its_size_within_the_host_limit() -> Result<()> {
        let frame = encode(RgbImage::new(1280, 720))?;
        assert_eq!((frame.width, frame.height), (1280, 720));
        assert!(frame.jpeg.starts_with(&[0xff, 0xd8]));
        let wide = encode(RgbImage::new(2560, 1440))?;
        assert_eq!(wide.width.max(wide.height), 1280);
        Ok(())
    }
}
