use super::*;
pub(super) use ene_platform_os::windows::physical;

pub(super) fn desktop() -> Result<Desktop> {
    let native = ene_platform_os::windows::foreground_monitor()?;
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
    use ene_platform_os::windows::input::{self, Button, Input as Native, InputError, Key, Point};
    let point = || {
        coordinates
            .map(|(x, y)| Point { x, y })
            .context("point is missing")
    };
    let native = match action {
        Input::Move { .. } => Native::Move(point()?),
        Input::Click { button, .. } => Native::Click {
            point: point()?,
            button: match button {
                Click::Left => Button::Left,
                Click::Right => Button::Right,
                Click::Double => Button::Double,
            },
        },
        Input::Scroll { steps, .. } => {
            ensure!(
                *steps != 0 && (-12..=12).contains(steps),
                "invalid scroll distance"
            );
            Native::Scroll {
                point: point()?,
                steps: *steps,
            }
        }
        Input::TypeText { text, .. } => {
            ensure!(
                !text.is_empty()
                    && text.encode_utf16().count() <= 512
                    && !text.chars().any(char::is_control),
                "enter at most 512 units of plain text"
            );
            Native::Text(text)
        }
        Input::Key { key, .. } => Native::Key(Key::parse(key).context("unsupported key")?),
        Input::Screenshot => anyhow::bail!("screenshot is not an input action"),
    };
    input::apply_input(
        desktop.focus,
        desktop.tick.context("input activity unavailable")?,
        native,
        permitted,
    )
    .map_err(|error| {
        if matches!(error.downcast_ref(), Some(InputError::Partial)) {
            UncertainInput.into()
        } else {
            error
        }
    })
}
