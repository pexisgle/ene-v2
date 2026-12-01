#[cfg(target_os = "linux")]
mod portal;
#[cfg(target_os = "linux")]
mod x11;
#[cfg(target_os = "linux")]
use x11 as native;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as native;

use anyhow::{Context, Result, ensure};
use ene_rpc as w;
#[cfg(not(windows))]
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use image::{ExtendedColorType, RgbImage, codecs::jpeg::JpegEncoder};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::time::{Duration, Instant};

const EDGE: u32 = 1280;
const MAX_JPEG: usize = 512 * 1024;
const KEYS: &[&str] = &[
    "Enter",
    "Tab",
    "Escape",
    "Backspace",
    "Delete",
    "Home",
    "End",
    "PageUp",
    "PageDown",
    "ArrowUp",
    "ArrowDown",
    "ArrowLeft",
    "ArrowRight",
    "Space",
];

#[derive(Debug, thiserror::Error)]
#[error(
    "Only part of the input was submitted. Capture a screenshot and verify the actual result before taking further action."
)]
pub(crate) struct UncertainInput;

pub(crate) fn available() -> bool {
    #[cfg(windows)]
    return true;
    #[cfg(target_os = "linux")]
    return if portal_session() {
        std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty())
    } else {
        std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
    };
    #[cfg(not(any(target_os = "linux", windows)))]
    false
}

pub(crate) fn automatic_capture_available() -> bool {
    available() && !portal_session()
}

pub(crate) fn portal_session() -> bool {
    cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

pub(crate) fn capability() -> w::Capability {
    w::Capability {
        name: "desktop.input".into(),
        schema_json: input_schema(portal_session()).to_string(),
        ..Default::default()
    }
}

fn input_schema(portal: bool) -> Value {
    if portal {
        return json!({"type":"object","properties":{"action":{"const":"screenshot"}},"required":["action"],"additionalProperties":false});
    }
    let mut schema = crate::network::capability_schema::<Input>();
    schema["type"] = json!("object");
    schema
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Screenshot,
    Move {
        #[schemars(extend("format" = "uuid"))]
        frame_id: String,
        #[schemars(range(max = EDGE - 1))]
        x: u32,
        #[schemars(range(max = EDGE - 1))]
        y: u32,
    },
    Click {
        #[schemars(extend("format" = "uuid"))]
        frame_id: String,
        #[schemars(range(max = EDGE - 1))]
        x: u32,
        #[schemars(range(max = EDGE - 1))]
        y: u32,
        button: Click,
    },
    Scroll {
        #[schemars(extend("format" = "uuid"))]
        frame_id: String,
        #[schemars(range(max = EDGE - 1))]
        x: u32,
        #[schemars(range(max = EDGE - 1))]
        y: u32,
        #[schemars(range(min = -12, max = 12), extend("not" = {"const": 0}))]
        steps: i32,
    },
    TypeText {
        #[schemars(extend("format" = "uuid"))]
        frame_id: String,
        #[schemars(length(min = 1, max = 512))]
        text: String,
    },
    Key {
        #[schemars(extend("format" = "uuid"))]
        frame_id: String,
        #[schemars(extend("enum" = KEYS))]
        key: String,
    },
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Click {
    Left,
    Right,
    Double,
}

impl Input {
    fn parse(args: Value) -> Result<Self> {
        let input = serde_json::from_value(args)?;
        match &input {
            Self::Scroll { steps, .. } => {
                ensure!(
                    *steps != 0 && (-12..=12).contains(steps),
                    "invalid scroll distance"
                );
            }
            Self::TypeText { text, .. } => {
                ensure!(
                    !text.is_empty()
                        && text.encode_utf16().count() <= 512
                        && !text.chars().any(char::is_control),
                    "enter at most 512 units of plain text"
                );
            }
            _ => {}
        }
        Ok(input)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bounds {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[derive(Clone, Copy)]
struct Desktop {
    focus: u64,
    region: Bounds,
    activity: Option<Instant>,
    tick: Option<u32>,
}

impl Desktop {
    fn matches(self, other: Self) -> bool {
        self.focus == other.focus
            && self.region == other.region
            && self.tick == other.tick
            && match (self.activity, other.activity) {
                (None, None) => true,
                (Some(old), Some(new)) => {
                    old.saturating_duration_since(new)
                        .max(new.saturating_duration_since(old))
                        <= Duration::from_millis(100)
                }
                _ => false,
            }
    }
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
    let input = Input::parse(args)?;
    #[cfg(target_os = "linux")]
    if portal_session() {
        *frame = None;
        ensure!(
            matches!(input, Input::Screenshot),
            "portal captures support screenshot only"
        );
        return Ok(Some(portal::capture().await?));
    }
    if matches!(input, Input::Screenshot) {
        *frame = None;
        let (next, wire) =
            tokio::task::spawn_blocking(move || native::physical(|| capture(run, &permitted)))
                .await??;
        *frame = Some(next);
        return Ok(Some(wire));
    }
    let frame = frame.take().context("capture a fresh screenshot first")?;
    tokio::task::spawn_blocking(move || {
        native::physical(|| apply(&frame, &run, &input, &permitted))
    })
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

fn apply(frame: &Frame, run: &str, input: &Input, permitted: &impl Fn() -> bool) -> Result<()> {
    let expected = match input {
        Input::Move { frame_id, .. }
        | Input::Click { frame_id, .. }
        | Input::Scroll { frame_id, .. }
        | Input::TypeText { frame_id, .. }
        | Input::Key { frame_id, .. } => frame_id,
        Input::Screenshot => anyhow::bail!("screenshot is not an input action"),
    };
    ensure!(
        frame.id == *expected && frame.run == run && frame.at.elapsed() < Duration::from_secs(60),
        "capture a fresh screenshot for this run"
    );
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
    #[cfg(windows)]
    return native::send(input, coordinates, current, permitted);
    #[cfg(not(windows))]
    send_native(input, coordinates, frame.desktop.focus, permitted)
}

#[cfg(not(windows))]
fn send_native(
    input: &Input,
    coordinates: Option<(i32, i32)>,
    focus: u64,
    permitted: &impl Fn() -> bool,
) -> Result<()> {
    native::check_target(coordinates, focus)?;
    let mut enigo = Enigo::new(&Settings::default())?;
    ensure!(permitted(), "desktop input permission expired");
    if let Some((x, y)) = coordinates {
        enigo.move_mouse(x, y, Coordinate::Abs)?;
        if !permitted() {
            return Err(UncertainInput.into());
        }
    }
    match input {
        Input::Move { .. } => {}
        Input::Click { button, .. } => {
            enigo.button(
                if matches!(button, Click::Right) {
                    Button::Right
                } else {
                    Button::Left
                },
                Direction::Click,
            )?;
            if matches!(button, Click::Double) {
                if !permitted() {
                    return Err(UncertainInput.into());
                }
                enigo.button(Button::Left, Direction::Click)?;
            }
        }
        Input::Scroll { steps, .. } => enigo.scroll(-steps, Axis::Vertical)?,
        Input::TypeText { text, .. } => enigo.text(text)?,
        Input::Key { key, .. } => enigo.key(
            match key.as_str() {
                "Enter" => Key::Return,
                "Tab" => Key::Tab,
                "Escape" => Key::Escape,
                "Backspace" => Key::Backspace,
                "Delete" => Key::Delete,
                "Home" => Key::Home,
                "End" => Key::End,
                "PageUp" => Key::PageUp,
                "PageDown" => Key::PageDown,
                "ArrowUp" => Key::UpArrow,
                "ArrowDown" => Key::DownArrow,
                "ArrowLeft" => Key::LeftArrow,
                "ArrowRight" => Key::RightArrow,
                "Space" => Key::Space,
                _ => anyhow::bail!("unsupported key"),
            },
            Direction::Click,
        )?,
        Input::Screenshot => unreachable!(),
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", windows)))]
mod native {
    use super::*;

    pub(super) fn physical<T>(_: impl FnOnce() -> Result<T>) -> Result<T> {
        anyhow::bail!("desktop capability unavailable")
    }

    pub(super) fn desktop() -> Result<Desktop> {
        anyhow::bail!("desktop capability unavailable")
    }

    pub(super) fn capture(_: Bounds) -> Result<RgbImage> {
        anyhow::bail!("desktop capability unavailable")
    }

    pub(super) fn check_target(_: Option<(i32, i32)>, _: u64) -> Result<()> {
        anyhow::bail!("desktop capability unavailable")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_input_is_rejected_before_native_dispatch() {
        for steps in [-13, 0, 13] {
            assert!(
                Input::parse(json!({"action":"scroll","frame_id":"f","x":0,"y":0,"steps":steps}))
                    .is_err()
            );
        }
        for text in [String::new(), "\n".into(), "😀".repeat(257)] {
            assert!(
                Input::parse(json!({"action":"type_text","frame_id":"f","text":text})).is_err()
            );
        }
    }

    #[test]
    fn input_schema_preserves_desktop_and_portal_limits() {
        let schema = input_schema(false);
        let portal = input_schema(true);
        let desktop = jsonschema::validator_for(&schema).unwrap();
        let portal = jsonschema::validator_for(&portal).unwrap();
        let frame = uuid::Uuid::nil().to_string();
        for (action, ok) in [
            (json!({"action":"screenshot"}), true),
            (json!({"action":"screenshot","extra":1}), false),
            (
                json!({"action":"move","frame_id":frame,"x":1279,"y":0}),
                true,
            ),
            (
                json!({"action":"move","frame_id":frame,"x":1280,"y":0}),
                false,
            ),
            (
                json!({"action":"click","frame_id":frame,"x":1,"y":2,"button":"double"}),
                true,
            ),
            (
                json!({"action":"scroll","frame_id":frame,"x":1,"y":2,"steps":0}),
                false,
            ),
            (
                json!({"action":"scroll","frame_id":frame,"x":1,"y":2,"steps":-12}),
                true,
            ),
            (json!({"action":"key","frame_id":frame,"key":"Tab"}), true),
            (
                json!({"action":"key","frame_id":frame,"key":"other"}),
                false,
            ),
            (
                json!({"action":"type_text","frame_id":frame,"text":"a".repeat(513)}),
                false,
            ),
            (json!({"action":"move","x":1,"y":2}), false),
        ] {
            assert_eq!(desktop.is_valid(&action), ok, "{action}");
            assert_eq!(
                portal.is_valid(&action),
                action == json!({"action":"screenshot"})
            );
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
