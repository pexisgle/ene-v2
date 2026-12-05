//! X11 desktop capture and synthetic input.
//!
//! One connection is opened per process: a pointer move used to pay a socket
//! connect and an X11 authentication round trip on every request.

use super::{Bounds, Click, Desktop, Input, Result, RgbImage, UncertainInput};
use anyhow::{Context as _, ensure};
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection as _,
    image::{BitsPerPixel, Image, ImageOrder},
    protocol::{
        screensaver::{self, ConnectionExt as _},
        xproto::{self, ConnectionExt as _, Screen},
    },
    rust_connection::RustConnection,
};

/// The process-wide X11 connection and the screen index it was opened for,
/// shared with the pod window's anchoring.
pub(crate) struct Display {
    pub(crate) connection: RustConnection,
    screen: usize,
}

static DISPLAY: OnceLock<Option<Display>> = OnceLock::new();

pub(crate) fn display() -> Result<&'static Display> {
    DISPLAY
        .get_or_init(|| {
            let (connection, screen) = x11rb::connect(None).ok()?;
            Some(Display { connection, screen })
        })
        .as_ref()
        .context("X11 display unavailable")
}

pub(crate) fn screen(display: &'static Display) -> Result<&'static Screen> {
    display
        .connection
        .setup()
        .roots
        .get(display.screen)
        .context("X11 screen missing")
}

pub(super) fn physical<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    f()
}

pub(super) fn desktop() -> Result<Desktop> {
    let display = display()?;
    let screen = screen(display)?;
    let idle = display
        .connection
        .screensaver_query_info(screen.root)?
        .reply()?;
    ensure!(!blanked(idle.state), "screen is locked or blanked");
    let focus = top_level(
        &display.connection,
        screen.root,
        display.connection.get_input_focus()?.reply()?.focus,
    )?;
    ensure!(focus != screen.root, "no focused application");
    let pid = display
        .connection
        .intern_atom(false, b"_NET_WM_PID")?
        .reply()?
        .atom;
    let pid = display
        .connection
        .get_property(false, focus, pid, xproto::AtomEnum::CARDINAL, 0, 1)?
        .reply()?;
    if let Some(pid) = pid.value32().and_then(|mut ids| ids.next()) {
        ensure!(pid != std::process::id(), "cannot automate Ene itself");
        let executable = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
        ensure!(
            !executable
                .as_ref()
                .and_then(|path| path.file_name())
                .is_some_and(|name| name == "ene-client-avatar"),
            "cannot automate Ene itself"
        );
    }
    Ok(Desktop {
        focus: u64::from(focus),
        region: Bounds {
            x: 0,
            y: 0,
            width: u32::from(screen.width_in_pixels),
            height: u32::from(screen.height_in_pixels),
        },
        activity: Instant::now()
            .checked_sub(Duration::from_millis(u64::from(idle.ms_since_user_input))),
        tick: None,
    })
}

/// Whether the X server is actively blanking or locking the screen.
///
/// `Disabled` is not a lock: it says the server stopped managing the screensaver
/// because the session owner does, which is the normal case under a
/// systemd-managed desktop that locks through its own lock surface.
fn blanked(state: u8) -> bool {
    state == u8::from(screensaver::State::ON) || state == u8::from(screensaver::State::CYCLE)
}

fn top_level(connection: &RustConnection, root: u32, mut window: u32) -> Result<u32> {
    ensure!(window > 1, "no focused application");
    for _ in 0..64 {
        let parent = connection.query_tree(window)?.reply()?.parent;
        if parent == root || window == root {
            return Ok(window);
        }
        window = parent;
    }
    anyhow::bail!("window hierarchy is unavailable")
}

pub(super) fn check_target(point: Option<(i32, i32)>, focus: u64) -> Result<()> {
    if let Some((x, y)) = point {
        let display = display()?;
        let screen = screen(display)?;
        let target = display
            .connection
            .translate_coordinates(screen.root, screen.root, x.try_into()?, y.try_into()?)?
            .reply()?
            .child;
        ensure!(
            u64::from(target) == focus,
            "pointer target is outside the captured application"
        );
    }
    Ok(())
}

pub(super) fn capture(region: Bounds) -> Result<RgbImage> {
    ensure!(
        u64::from(region.width) * u64::from(region.height) <= 40_000_000,
        "screen is too large"
    );
    let display = display()?;
    let screen = screen(display)?;
    let (image, visual_id) = Image::get(
        &display.connection,
        screen.root,
        region.x.try_into()?,
        region.y.try_into()?,
        region.width.try_into()?,
        region.height.try_into()?,
    )?;
    ensure!(
        matches!(
            image.bits_per_pixel(),
            BitsPerPixel::B24 | BitsPerPixel::B32
        ),
        "unsupported X11 pixel format"
    );
    let visual = screen
        .allowed_depths
        .iter()
        .flat_map(|depth| &depth.visuals)
        .find(|visual| visual.visual_id == visual_id)
        .context("X11 screen visual missing")?;
    let masks = [visual.red_mask, visual.green_mask, visual.blue_mask];
    if let Some(pixels) = rgb_fast_path(&image, masks) {
        return Ok(pixels);
    }
    Ok(RgbImage::from_fn(region.width, region.height, |x, y| {
        let pixel = image.get_pixel(x as u16, y as u16);
        image::Rgb(masks.map(|mask| scale(pixel, mask)))
    }))
}

/// Swizzles the standard TrueColor layout byte-wise.
///
/// The generic path decodes three variable shifts per pixel, which dominates a
/// full-screen capture; the common layout needs only a byte rotation.
fn rgb_fast_path(image: &Image<'_>, masks: [u32; 3]) -> Option<RgbImage> {
    const STANDARD: [u32; 3] = [0x00ff_0000, 0x0000_ff00, 0x0000_00ff];
    let width = usize::from(image.width());
    let height = usize::from(image.height());
    if masks != STANDARD
        || image.bits_per_pixel() != BitsPerPixel::B32
        || !matches!(image.depth(), 24 | 32)
        || width == 0
        || height == 0
    {
        return None;
    }
    let stride = image.data().len() / height;
    if stride < width * 4 {
        return None;
    }
    let mut pixels = Vec::with_capacity(width * height * 3);
    for row in image.data().chunks_exact(stride).take(height) {
        for &[first, second, third, fourth] in row.get(..width * 4)?.as_chunks::<4>().0 {
            let rgb = match image.byte_order() {
                ImageOrder::LsbFirst => [third, second, first],
                ImageOrder::MsbFirst => [second, third, fourth],
            };
            pixels.extend_from_slice(&rgb);
        }
    }
    RgbImage::from_raw(image.width().into(), image.height().into(), pixels)
}

fn scale(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    (u64::from((pixel & mask) >> shift) * 255 / u64::from(mask >> shift)) as u8
}

/// Releases the modifiers a previous submission may have left pressed.
///
/// An interrupted action can stop between a modifier press and its release, and
/// the next action would then be composed with it.
fn release_modifiers(enigo: &mut Enigo) -> Result<()> {
    for modifier in [Key::Shift, Key::Control, Key::Alt, Key::Meta] {
        enigo.key(modifier, Direction::Release)?;
    }
    Ok(())
}

fn key(name: &str) -> Option<Key> {
    Some(match name {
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
        _ => return None,
    })
}

pub(super) fn send(
    action: &Input,
    coordinates: Option<(i32, i32)>,
    desktop: Desktop,
    permitted: &impl Fn() -> bool,
) -> Result<()> {
    check_target(coordinates, desktop.focus)?;
    let mut enigo = Enigo::new(&Settings::default())?;
    release_modifiers(&mut enigo)?;
    ensure!(permitted(), "desktop input permission expired");
    if let Some((x, y)) = coordinates {
        enigo.move_mouse(x, y, Coordinate::Abs)?;
        if !permitted() {
            return Err(UncertainInput.into());
        }
    }
    match action {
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
        Input::Scroll { steps, .. } => enigo.scroll(-*steps, Axis::Vertical)?,
        Input::TypeText { text, .. } => enigo.text(text)?,
        Input::Key { key: name, .. } => {
            enigo.key(key(name).context("unsupported key")?, Direction::Click)?;
        }
        Input::Screenshot => anyhow::bail!("screenshot is not an input action"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;
    use x11rb::{
        image::ScanlinePad,
        protocol::xproto::{CreateWindowAux, EventMask, InputFocus, WindowClass},
    };

    #[test]
    fn every_key_name_has_a_key() {
        for name in crate::computer::KEYS {
            assert!(key(name).is_some(), "{name}");
        }
        assert!(key("F13").is_none());
    }

    fn image(data: &[u8], order: ImageOrder) -> Image<'_> {
        let image = Image::new(
            2,
            1,
            ScanlinePad::Pad32,
            24,
            BitsPerPixel::B32,
            order,
            Cow::Borrowed(data),
        );
        image.unwrap()
    }

    #[test]
    fn fast_path_swizzles_both_byte_orders() {
        let little = image(
            &[0x33, 0x22, 0x11, 0x00, 0x66, 0x55, 0x44, 0x00],
            ImageOrder::LsbFirst,
        );
        let pixels = rgb_fast_path(&little, [0x00ff_0000, 0x0000_ff00, 0x0000_00ff]).unwrap();
        assert_eq!(pixels.get_pixel(0, 0).0, [0x11, 0x22, 0x33]);
        assert_eq!(pixels.get_pixel(1, 0).0, [0x44, 0x55, 0x66]);

        let big = image(
            &[0x00, 0x11, 0x22, 0x33, 0x00, 0x44, 0x55, 0x66],
            ImageOrder::MsbFirst,
        );
        let pixels = rgb_fast_path(&big, [0x00ff_0000, 0x0000_ff00, 0x0000_00ff]).unwrap();
        assert_eq!(pixels.get_pixel(0, 0).0, [0x11, 0x22, 0x33]);
        assert_eq!(pixels.get_pixel(1, 0).0, [0x44, 0x55, 0x66]);
    }

    #[test]
    fn fast_path_declines_layouts_it_cannot_swizzle() {
        let data = [0u8; 8];
        let direct = image(&data, ImageOrder::LsbFirst);
        assert!(rgb_fast_path(&direct, [0x00ff_0000, 0x0000_00ff, 0x0000_ff00]).is_none());
    }

    #[test]
    fn only_an_active_screensaver_counts_as_locked() {
        assert!(!blanked(u8::from(screensaver::State::OFF)));
        assert!(!blanked(u8::from(screensaver::State::DISABLED)));
        assert!(blanked(u8::from(screensaver::State::ON)));
        assert!(blanked(u8::from(screensaver::State::CYCLE)));
    }

    #[test]
    #[ignore = "requires an X display; run under Xvfb"]
    fn captures_the_focused_window() -> Result<()> {
        let display = x11rb::connect(None)?.0;
        let screen = &display.setup().roots[0];
        let window = display.generate_id()?;
        display
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                screen.root,
                0,
                0,
                screen.width_in_pixels,
                screen.height_in_pixels,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new()
                    .background_pixel(screen.white_pixel)
                    .event_mask(EventMask::KEY_PRESS),
            )?
            .check()?;
        display.map_window(window)?.check()?;
        display
            .set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)?
            .check()?;
        display.flush()?;
        let region = Bounds {
            x: 0,
            y: 0,
            width: u32::from(screen.width_in_pixels),
            height: u32::from(screen.height_in_pixels),
        };
        let frame = physical(|| capture(region))?;
        assert_eq!(frame.get_pixel(0, 0).0, [255; 3]);
        assert!(display.poll_for_event()?.is_none());
        Ok(())
    }
}
