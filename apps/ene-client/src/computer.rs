pub(crate) use ene_platform_os::computer::{
    UncertainInput, automatic_capture_available, available, portal_session,
};

use anyhow::{Context, Result, ensure};
use ene_platform_os::computer::{self as native, Bounds, Desktop, Input};
use ene_rpc as w;
use image::{ExtendedColorType, RgbImage, codecs::jpeg::JpegEncoder};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::time::{Duration, Instant};

const EDGE: u32 = 1280;
const MAX_JPEG: usize = 512 * 1024;
/// The furthest one scroll call may travel, in wheel steps.
const STEPS: i32 = 12;
/// The most UTF-16 units one `type_text` call may enter.
const TEXT_LIMIT: usize = 512;

/// The fields `desktop.input` declares, checked when a call arrives.
const FIELDS: [&str; 8] = [
    "action", "frame_id", "x", "y", "button", "steps", "text", "key",
];

pub(crate) fn capability() -> w::Capability {
    w::Capability {
        name: "desktop.input".into(),
        description: "Capture or control the application in focus. `screenshot` takes no other \
                      field. `move`, `click` and `scroll` pass frame_id from the latest \
                      screenshot plus x and y inside it, `click` a button and `scroll` signed \
                      steps. `type_text` passes frame_id and text, `key` frame_id and key. Every \
                      action except `screenshot` acts on that frame and needs a fresh capture. A frame_id \
                      is only ever the id a screenshot returned, never a window id from \
                      another tool."
            .into(),
        schema_json: input_schema(portal_session()).to_string(),
        ..Default::default()
    }
}

/// The arguments this capability declares.
///
/// A tagged enum would describe the actions best, but providers reject a
/// top-level `oneOf` in a tool schema (see `ene_host::device::grants`), so one
/// flat object lists every field and `parse` enforces which ones apply.
fn input_schema(portal: bool) -> Value {
    if portal {
        return json!({"type":"object","properties":{"action":{"const":"screenshot"}},"required":["action"],"additionalProperties":false});
    }
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["screenshot", "move", "click", "scroll", "type_text", "key"],
                "description": "The desktop action to run.",
            },
            "frame_id": {
                "type": "string",
                "format": "uuid",
                "description": "Id of the screenshot to act on, copied from the returned frame.",
            },
            "x": {
                "type": "integer",
                "minimum": 0,
                "maximum": EDGE - 1,
                "description": "Horizontal pixel inside that frame.",
            },
            "y": {
                "type": "integer",
                "minimum": 0,
                "maximum": EDGE - 1,
                "description": "Vertical pixel inside that frame.",
            },
            "button": {
                "type": "string",
                "enum": ["left", "right", "double"],
                "description": "Which click to send.",
            },
            "steps": {
                "type": "integer",
                "minimum": -STEPS,
                "maximum": STEPS,
                "not": {"const": 0},
                "description": "Wheel steps: negative scrolls up, positive scrolls down.",
            },
            "text": {
                "type": "string",
                "minLength": 1,
                "maxLength": TEXT_LIMIT,
                "description": "Plain text to type, without control characters.",
            },
            "key": {
                "type": "string",
                "enum": native::KEYS,
                "description": "A key to press.",
            },
        },
        "required": ["action"],
        "additionalProperties": false,
    })
}

fn parse(args: Value) -> Result<Input> {
    let object = args.as_object().context("desktop input arguments")?;
    // `serde` rejects an unknown field on the struct variants only; the unit
    // variant of an internally tagged enum skips it, so the declared field set
    // is checked here for every action.
    ensure!(
        object.keys().all(|key| FIELDS.contains(&key.as_str())),
        "unknown desktop input field"
    );
    // A small model often acts before looking; say what to do instead of
    // naming the missing field.
    ensure!(
        object.get("action").and_then(Value::as_str) == Some("screenshot")
            || object.contains_key("frame_id"),
        "take a screenshot first, then pass its frame_id with this action"
    );
    // `serde_json::from_value(args)?` moves `args`, which `object` borrows, so
    // the field count is read first.
    let field_count = object.len();
    let input: Input = serde_json::from_value(args)?;
    // The bounds below repeat the declared schema so a call that skipped it is
    // refused too, and cover the rules JSON Schema cannot express: UTF-16 units
    // and control characters.
    match &input {
        // The unit variant of an internally tagged enum ignores every other
        // field, so `{"action":"screenshot","x":1}` is refused here.
        Input::Screenshot => ensure!(field_count == 1, "screenshot takes no other fields"),
        Input::Move { x, y, .. } | Input::Click { x, y, .. } => inside(*x, *y)?,
        Input::Scroll { x, y, steps, .. } => {
            inside(*x, *y)?;
            ensure!(
                (-STEPS..=STEPS).contains(steps) && *steps != 0,
                "scroll between -{STEPS} and {STEPS} steps"
            );
        }
        Input::TypeText { text, .. } => ensure!(
            !text.is_empty()
                && text.encode_utf16().count() <= TEXT_LIMIT
                && !text.chars().any(char::is_control),
            "enter at most {TEXT_LIMIT} units of plain text"
        ),
        Input::Key { key, .. } => ensure!(
            native::KEYS.contains(&key.as_str()),
            "press one of the supported key names"
        ),
    }
    Ok(input)
}

/// Rejects a point the declared schema bounds.
fn inside(x: u32, y: u32) -> Result<()> {
    ensure!(x < EDGE && y < EDGE, "point outside the captured frame");
    Ok(())
}

pub(crate) struct Frame {
    id: String,
    run: String,
    at: Instant,
    width: u32,
    height: u32,
    desktop: Desktop,
    pixels: [u8; 32],
}

fn point(region: Bounds, size: (u32, u32), x: u32, y: u32) -> Result<(i32, i32)> {
    ensure!(x < size.0 && y < size.1, "point outside frame");
    let pixel =
        |v, dst, src| ((2 * i64::from(v) + 1) * i64::from(dst) / (2 * i64::from(src))) as i32;
    Ok((
        region.x + pixel(x, region.width, size.0),
        region.y + pixel(y, region.height, size.1),
    ))
}

pub(crate) async fn execute(
    frame: &mut Option<Frame>,
    run: String,
    args: Value,
    permitted: impl Fn() -> bool + Send + 'static,
) -> Result<Option<w::ScreenFrame>> {
    ensure!(permitted(), "desktop input permission expired");
    ensure!(
        available() && !run.is_empty(),
        "desktop capability unavailable"
    );
    let input = parse(args)?;
    #[cfg(target_os = "linux")]
    if portal_session() {
        *frame = None;
        ensure!(
            matches!(input, Input::Screenshot),
            "portal captures support screenshot only"
        );
        return Ok(Some(encode(native::portal_capture().await?)?));
    }
    let (Input::Move { frame_id, .. }
    | Input::Click { frame_id, .. }
    | Input::Scroll { frame_id, .. }
    | Input::TypeText { frame_id, .. }
    | Input::Key { frame_id, .. }) = &input
    else {
        *frame = None;
        let (next, wire) =
            tokio::task::spawn_blocking(move || native::physical(|| capture(run, &permitted)))
                .await??;
        *frame = Some(next);
        return Ok(Some(wire));
    };
    let frame = frame.take().context("capture a fresh screenshot first")?;
    ensure!(
        frame.id == *frame_id && frame.run == run && frame.at.elapsed() < Duration::from_secs(60),
        "capture a fresh screenshot for this run"
    );
    tokio::task::spawn_blocking(move || native::physical(|| apply(&frame, &input, &permitted)))
        .await??;
    Ok(None)
}

/// Captures only on platforms that can observe without opening a share dialog.
pub(crate) async fn observe_frame() -> Option<w::ScreenFrame> {
    if !automatic_capture_available() {
        return None;
    }
    tokio::task::spawn_blocking(|| native::physical(|| capture(String::new(), &|| true)))
        .await
        .ok()?
        .ok()
        .map(|(_, frame)| frame)
}

fn capture(run: String, permitted: &impl Fn() -> bool) -> Result<(Frame, w::ScreenFrame)> {
    let desktop = focused(None, permitted, native::desktop)?;
    let at = Instant::now();
    let pixels = native::capture(desktop.region)?;
    ensure!(
        desktop.matches(native::desktop()?),
        "desktop changed while capturing"
    );
    let digest = Sha256::digest(pixels.as_raw()).into();
    let wire = encode(pixels)?;
    Ok((
        Frame {
            id: wire.id.clone(),
            run,
            at,
            width: wire.width,
            height: wire.height,
            desktop,
            pixels: digest,
        },
        wire,
    ))
}

pub(crate) fn encode(pixels: RgbImage) -> Result<w::ScreenFrame> {
    let (pixels, (width, height)) = resize(pixels);
    let mut jpeg = Vec::new();
    for quality in [75, 55, 35] {
        jpeg.clear();
        JpegEncoder::new_with_quality(&mut jpeg, quality).encode(
            pixels.as_raw(),
            width,
            height,
            ExtendedColorType::Rgb8,
        )?;
        if jpeg.len() <= MAX_JPEG {
            break;
        }
    }
    ensure!(
        jpeg.len() <= MAX_JPEG,
        "screen capture exceeds the supported size"
    );
    Ok(w::ScreenFrame {
        id: crate::network::id(),
        width,
        height,
        jpeg,
        ..Default::default()
    })
}

fn resize(pixels: RgbImage) -> (RgbImage, (u32, u32)) {
    let size = pixels.dimensions();
    let edge = size.0.max(size.1);
    if edge <= EDGE {
        return (pixels, size);
    }
    let scale = |v| (u64::from(v) * u64::from(EDGE) / u64::from(edge)).max(1) as u32;
    let size = (scale(size.0), scale(size.1));
    (
        image::imageops::resize(
            &pixels,
            size.0,
            size.1,
            image::imageops::FilterType::Triangle,
        ),
        size,
    )
}

fn focused(
    expected: Option<Desktop>,
    permitted: &impl Fn() -> bool,
    mut read: impl FnMut() -> Result<Desktop>,
) -> Result<Desktop> {
    let until = Instant::now() + Duration::from_secs(4);
    loop {
        ensure!(permitted(), "desktop input permission expired");
        if let Ok(desktop) = read()
            && expected.is_none_or(|before| {
                before.focus == desktop.focus && before.region == desktop.region
            })
        {
            ensure!(permitted(), "desktop input permission expired");
            return Ok(desktop);
        }
        ensure!(
            Instant::now() < until,
            "the captured application is not focused"
        );
        std::thread::sleep(Duration::from_millis(125));
    }
}

fn apply(frame: &Frame, input: &Input, permitted: &impl Fn() -> bool) -> Result<()> {
    let coordinates = match input {
        Input::Move { x, y, .. } | Input::Click { x, y, .. } | Input::Scroll { x, y, .. } => Some(
            point(frame.desktop.region, (frame.width, frame.height), *x, *y)?,
        ),
        _ => None,
    };
    let current = focused(Some(frame.desktop), permitted, native::desktop)?;
    let pixels = native::capture(current.region)?;
    ensure!(
        <[u8; 32]>::from(Sha256::digest(pixels.as_raw())) == frame.pixels,
        "the screen changed since capture"
    );
    ensure!(
        current.matches(native::desktop()?),
        "desktop changed during verification"
    );
    native::send(input, coordinates, current, permitted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_schema_is_a_flat_object_the_host_accepts() {
        // `ene_host::device::grants::validate` rejects a schema that is not a
        // plain object at the top or that exceeds its byte limit.
        for schema in [input_schema(false), input_schema(true)] {
            let object = schema.as_object().expect("an object schema");
            assert_eq!(object["type"], json!("object"), "{schema}");
            for key in ["anyOf", "oneOf", "allOf", "enum", "const", "not"] {
                assert!(!object.contains_key(key), "top-level {key} in {schema}");
            }
            assert!(schema.to_string().len() <= 8_000, "{schema}");
        }
    }

    #[test]
    fn input_schema_declares_every_action_field() {
        let schema = input_schema(false);
        let properties = &schema["properties"];
        let declared = properties.as_object().expect("declared fields");
        assert_eq!(declared.len(), FIELDS.len());
        for field in FIELDS {
            assert!(declared.contains_key(field), "{field}");
        }
        assert_eq!(
            properties["action"]["enum"],
            json!(["screenshot", "move", "click", "scroll", "type_text", "key"])
        );
        assert_eq!(properties["frame_id"]["format"], json!("uuid"));
        for axis in ["x", "y"] {
            assert_eq!(properties[axis]["minimum"], json!(0));
            assert_eq!(properties[axis]["maximum"], json!(EDGE - 1));
        }
        assert_eq!(
            properties["button"]["enum"],
            json!(["left", "right", "double"])
        );
        assert_eq!(properties["steps"]["minimum"], json!(-STEPS));
        assert_eq!(properties["steps"]["maximum"], json!(STEPS));
        assert_eq!(properties["steps"]["not"], json!({"const": 0}));
        assert_eq!(properties["text"]["minLength"], json!(1));
        assert_eq!(properties["text"]["maxLength"], json!(TEXT_LIMIT));
        assert_eq!(properties["key"]["enum"], json!(native::KEYS));
        assert_eq!(schema["required"], json!(["action"]));
        assert_eq!(schema["additionalProperties"], json!(false));
    }

    #[test]
    fn input_schema_and_parse_agree_on_every_action() {
        let validator = jsonschema::validator_for(&input_schema(false)).expect("a valid schema");
        let frame = uuid::Uuid::nil().to_string();
        let cases = [
            (json!({"action":"screenshot"}), true),
            (json!({"action":"screenshot","extra":1}), false),
            (
                json!({"action":"move","frame_id":frame,"x":1,"y":2,"extra":1}),
                false,
            ),
            (json!({"action":"move","frame_id":frame,"x":0,"y":0}), true),
            (
                json!({"action":"move","frame_id":frame,"x":1279,"y":1279}),
                true,
            ),
            (
                json!({"action":"move","frame_id":frame,"x":1280,"y":0}),
                false,
            ),
            (
                json!({"action":"move","frame_id":frame,"x":0,"y":1280}),
                false,
            ),
            (
                json!({"action":"move","frame_id":frame,"x":-1,"y":0}),
                false,
            ),
            (
                json!({"action":"click","frame_id":frame,"x":1,"y":2,"button":"double"}),
                true,
            ),
            (
                json!({"action":"click","frame_id":frame,"x":1,"y":2,"button":"middle"}),
                false,
            ),
            (
                json!({"action":"click","frame_id":frame,"x":1280,"y":2,"button":"left"}),
                false,
            ),
            (
                json!({"action":"scroll","frame_id":frame,"x":1,"y":2,"steps":-12}),
                true,
            ),
            (
                json!({"action":"scroll","frame_id":frame,"x":1,"y":2,"steps":12}),
                true,
            ),
            (
                json!({"action":"scroll","frame_id":frame,"x":1,"y":2,"steps":0}),
                false,
            ),
            (
                json!({"action":"scroll","frame_id":frame,"x":1,"y":2,"steps":13}),
                false,
            ),
            (
                json!({"action":"scroll","frame_id":frame,"x":1,"y":2,"steps":-13}),
                false,
            ),
            (
                json!({"action":"scroll","frame_id":frame,"x":1280,"y":2,"steps":1}),
                false,
            ),
            (json!({"action":"key","frame_id":frame,"key":"Tab"}), true),
            (json!({"action":"key","frame_id":frame,"key":"Space"}), true),
            (
                json!({"action":"key","frame_id":frame,"key":"other"}),
                false,
            ),
            (json!({"action":"key","frame_id":frame,"key":"tab"}), false),
            (
                json!({"action":"type_text","frame_id":frame,"text":"hi"}),
                true,
            ),
            (
                json!({"action":"type_text","frame_id":frame,"text":""}),
                false,
            ),
            (
                json!({"action":"type_text","frame_id":frame,"text":"a".repeat(513)}),
                false,
            ),
            (json!({"action":"jump"}), false),
            (json!({}), false),
        ];
        for (payload, accepted) in cases {
            assert_eq!(validator.is_valid(&payload), accepted, "schema {payload}");
            assert_eq!(parse(payload.clone()).is_ok(), accepted, "parse {payload}");
        }
    }

    #[test]
    fn parse_rejects_what_the_schema_cannot_express() {
        // One flat object cannot require a field per action, so `parse` refuses
        // the missing ones, and it also covers the rules JSON Schema cannot
        // express: control characters and UTF-16 units.
        let validator = jsonschema::validator_for(&input_schema(false)).expect("a valid schema");
        let frame = uuid::Uuid::nil().to_string();
        for payload in [
            json!({"action":"screenshot","x":1}),
            json!({"action":"move","x":1,"y":2}),
            json!({"action":"click","frame_id":frame,"x":1,"y":2}),
            json!({"action":"scroll","frame_id":frame,"x":1,"y":2}),
            json!({"action":"key","frame_id":frame}),
            json!({"action":"type_text","frame_id":frame}),
            json!({"action":"type_text","text":"hi"}),
            json!({"action":"type_text","frame_id":frame,"text":"\n"}),
            json!({"action":"type_text","frame_id":frame,"text":"😀".repeat(257)}),
        ] {
            assert!(validator.is_valid(&payload), "{payload}");
            assert!(parse(payload.clone()).is_err(), "{payload}");
        }
    }

    #[test]
    fn acting_without_a_frame_says_to_take_a_screenshot_first() {
        let Err(error) = parse(json!({"action":"type_text","text":"hello"})) else {
            panic!("an action without a frame is refused");
        };
        assert!(error.to_string().contains("screenshot first"), "{error}");
    }

    #[test]
    fn the_portal_declaration_accepts_a_screenshot_only() {
        let validator = jsonschema::validator_for(&input_schema(true)).expect("a valid schema");
        let frame = uuid::Uuid::nil().to_string();
        for (payload, accepted) in [
            (json!({"action":"screenshot"}), true),
            (json!({"action":"screenshot","extra":1}), false),
            (json!({"action":"move","frame_id":frame,"x":1,"y":2}), false),
        ] {
            assert_eq!(validator.is_valid(&payload), accepted, "{payload}");
        }
    }

    #[test]
    fn revoking_input_during_focus_lookup_prevents_submission() {
        let enabled = std::cell::Cell::new(true);
        let read = || {
            enabled.set(false);
            Ok(Desktop {
                focus: 1,
                region: Bounds {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                activity: None,
                tick: None,
            })
        };
        let mut submitted = 0;
        if focused(None, &|| enabled.get(), read).is_ok() {
            submitted += 1;
        }
        assert_eq!(submitted, 0);
    }

    #[test]
    fn scaled_coordinates_preserve_negative_origins() -> Result<()> {
        let rect = Bounds {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(point(rect, (1280, 720), 0, 0)?, (-1920, 0));
        assert_eq!(point(rect, (1280, 720), 1279, 719)?, (-1, 1079));
        assert!(point(rect, (1280, 720), 1280, 719).is_err());
        Ok(())
    }
}
