//! Pictures of an X11 screen.

use super::{Bounds, Front, RgbImage};
use crate::x11::display;
use anyhow::{Context as _, Result, ensure};
use x11rb::{
    image::{BitsPerPixel, Image, ImageOrder},
    protocol::xproto::{self, ConnectionExt as _},
    rust_connection::RustConnection,
};

/// Wayland gives a picture only of what the person picks in a share dialog.
pub fn available() -> bool {
    !crate::wayland_session() && crate::names_a_display("DISPLAY")
}

pub(super) fn front() -> Result<Front> {
    let display = display()?;
    display.idle()?;
    let (connection, screen) = (&display.connection, display.screen()?);
    let focus = connection.get_input_focus()?.reply()?.focus;
    let window = top_level(connection, screen.root, focus)?;
    ensure!(window != screen.root, "no application is in front");
    let pid = connection.intern_atom(false, b"_NET_WM_PID")?.reply()?.atom;
    let pid = connection
        .get_property(false, window, pid, xproto::AtomEnum::CARDINAL, 0, 1)?
        .reply()?;
    let owner = pid.value32().and_then(|mut ids| ids.next());
    ensure!(owner != Some(std::process::id()), "ene itself is in front");
    Ok(Front {
        window: u64::from(window),
        screen: Bounds {
            x: 0,
            y: 0,
            width: u32::from(screen.width_in_pixels),
            height: u32::from(screen.height_in_pixels),
        },
    })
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

pub(super) fn capture(region: Bounds) -> Result<RgbImage> {
    ensure!(
        u64::from(region.width) * u64::from(region.height) <= 40_000_000,
        "screen is too large"
    );
    let display = display()?;
    let screen = display.screen()?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;
    use x11rb::{
        connection::Connection as _,
        image::ScanlinePad,
        protocol::xproto::{CreateWindowAux, EventMask, InputFocus, WindowClass},
    };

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
        let frame = capture(region)?;
        assert_eq!(frame.get_pixel(0, 0).0, [255; 3]);
        assert!(display.poll_for_event()?.is_none());
        Ok(())
    }
}
