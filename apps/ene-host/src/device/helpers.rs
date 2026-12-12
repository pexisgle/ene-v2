//! Pure wire rules the device commands apply: what a capability does to the
//! world, and which frames a device may return.

use crate::error::invalid;
use anyhow::Result;
use ene_rpc as w;
use serde_json::Value;

/// Whether a capability call changes nothing on the device, so it needs no
/// approval: what the capability declares, or a screenshot.
pub(super) fn read_only(
    capability: &w::Capability,
    arguments: &serde_json::Map<String, Value>,
) -> bool {
    capability.read_only
        || (capability.name == "desktop.input"
            && arguments.get("action").and_then(Value::as_str) == Some("screenshot"))
}

/// Any capability may return one picture, but only with a completed result
/// and only when it looks like a bounded JPEG.
pub(super) fn frame(result: &w::OperationResult, frame: &w::ScreenFrame) -> Result<()> {
    if result.outcome != w::Outcome::Completed {
        return Err(invalid("a picture comes only with a completed result"));
    }
    validate_frame(frame)
}

/// The longest edge a picture may have: what screen-control tools send as is.
pub(crate) const FRAME_EDGE: u32 = 1568;

pub(super) fn validate_frame(frame: &w::ScreenFrame) -> Result<()> {
    if !(1..=FRAME_EDGE).contains(&frame.width)
        || !(1..=FRAME_EDGE).contains(&frame.height)
        || frame.jpeg.len() > 512 * 1024
        || uuid::Uuid::parse_str(&frame.id).is_err()
    {
        return Err(invalid("invalid screen capture"));
    }
    use image::ImageDecoder as _;
    let decoder = image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(&frame.jpeg))
        .map_err(|_| invalid("invalid screen JPEG"))?;
    if decoder.dimensions() != (frame.width, frame.height) {
        return Err(invalid("screen JPEG dimensions do not match metadata"));
    }
    Ok(())
}
