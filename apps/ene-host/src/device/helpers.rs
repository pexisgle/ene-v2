//! Pure wire rules the device commands apply: what a capability does to the
//! world, and which frames a device may return.

use crate::error::invalid;
use anyhow::Result;
use ene_core::policy::Effect;
use ene_rpc as w;
use serde_json::Value;

/// The effect a granted capability declares.
///
/// Shell commands are execution whatever the platform calls them, so the
/// approval gate and the destructive-command hard deny always see them.
/// Watching a window is read-only perception.
pub(super) fn effect(capability: &str, arguments: &serde_json::Map<String, Value>) -> Effect {
    match capability {
        "desktop.input"
            if arguments.get("action").and_then(Value::as_str) == Some("screenshot") =>
        {
            Effect::Read
        }
        "work.write" | "work.edit" => Effect::Write,
        "work.read" | "work.grep" | "work.find" | "work.ls" => Effect::Read,
        "work.bash" | "work.powershell" => Effect::Execute,
        name if name.starts_with("eye.") => Effect::Read,
        name if name.starts_with("body.") => Effect::Read,
        _ => Effect::Execute,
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
