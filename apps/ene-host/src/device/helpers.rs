//! Pure wire rules the device commands apply: what a capability does to the
//! world, and which frames a device may return.

use crate::error::invalid;
use anyhow::Result;
use ene_rpc as w;
use serde_json::Value;

/// Whether a capability call changes nothing on the device, so it needs no
/// approval: reads, screenshots, perception and the avatar's own gestures.
pub(super) fn read_only(capability: &str, arguments: &serde_json::Map<String, Value>) -> bool {
    match capability {
        "desktop.input" => arguments.get("action").and_then(Value::as_str) == Some("screenshot"),
        "work.read" | "work.grep" | "work.find" | "work.ls" => true,
        name => name.starts_with("eye.") || name.starts_with("body."),
    }
}

/// A frame is only accepted for a completed read or a screenshot, and only when
/// it looks like a bounded JPEG.
pub(super) fn frame(
    result: &w::DeviceResult,
    frame: &w::ScreenFrame,
    capability: &str,
    arguments_json: &str,
) -> Result<()> {
    let arguments: Value = serde_json::from_str(arguments_json)?;
    if result.outcome != w::Outcome::Completed
        || !(capability == "work.read"
            || (capability == "desktop.input" && arguments["action"] == "screenshot"))
    {
        return Err(invalid("screen capture is not allowed for this operation"));
    }
    validate_frame(frame)
}

pub(super) fn validate_frame(frame: &w::ScreenFrame) -> Result<()> {
    if !(1..=1280).contains(&frame.width)
        || !(1..=1280).contains(&frame.height)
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
