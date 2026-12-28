//! Checks the pictures a device sends.

use crate::error::invalid;
use anyhow::{Result, ensure};
use ene_rpc as w;
use image::{ImageDecoder as _, codecs::jpeg::JpegDecoder};

/// Refuses a picture that is no JPEG or larger than a device may send.
pub(super) fn validate(frame: &w::ScreenFrame) -> Result<()> {
    let size = JpegDecoder::new(std::io::Cursor::new(&frame.jpeg))
        .map_err(|_| invalid("invalid screen JPEG"))?
        .dimensions();
    ensure!(
        frame.jpeg.len() <= w::ScreenFrame::MAX_BYTES
            && size.0.max(size.1) <= w::ScreenFrame::MAX_EDGE,
        invalid("the screen capture is too large")
    );
    Ok(())
}
