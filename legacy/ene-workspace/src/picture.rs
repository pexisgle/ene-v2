//! Pictures as a model is shown them: JPEGs of a bounded size.

use anyhow::{Context as _, Result, ensure};
use image::{
    ExtendedColorType, ImageReader, Limits, RgbImage,
    codecs::jpeg::JpegEncoder,
    imageops::{FilterType, resize},
};
use std::io::Cursor;

/// The longest edge that is shown.
const EDGE: u32 = 1280;
/// The most bytes of a JPEG.
const LIMIT: usize = 512 * 1024;

/// The pixels of an image file, as far as they fit in a bounded memory.
pub fn decode(file: &[u8]) -> Result<RgbImage> {
    let mut reader = ImageReader::new(Cursor::new(file)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(192 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().context("the image cannot be read")?;
    Ok(image.into_rgb8())
}

/// The picture no larger than it is shown, in its own proportions.
pub fn shrink(pixels: RgbImage) -> RgbImage {
    let (width, height) = pixels.dimensions();
    let edge = width.max(height);
    if edge <= EDGE {
        return pixels;
    }
    let scale = |side| (u64::from(side) * u64::from(EDGE) / u64::from(edge)).max(1) as u32;
    resize(&pixels, scale(width), scale(height), FilterType::Triangle)
}

/// The picture as a JPEG, as good as its bytes allow.
pub fn encode(pixels: &RgbImage) -> Result<Vec<u8>> {
    let (width, height) = pixels.dimensions();
    let mut jpeg = Vec::new();
    for quality in [75, 55, 35] {
        jpeg.clear();
        let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, quality);
        encoder.encode(pixels, width, height, ExtendedColorType::Rgb8)?;
        if jpeg.len() <= LIMIT {
            break;
        }
    }
    ensure!(jpeg.len() <= LIMIT, "the picture is too large to send");
    Ok(jpeg)
}

/// An image file as a model is shown it.
pub fn shown(file: &[u8]) -> Result<Vec<u8>> {
    encode(&shrink(decode(file)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Result<Vec<u8>> {
        let mut file = Cursor::new(Vec::new());
        RgbImage::new(width, height).write_to(&mut file, image::ImageFormat::Png)?;
        Ok(file.into_inner())
    }

    /// A picture of any size leaves within the limits, in its own proportions.
    #[test]
    fn a_picture_is_shown_no_larger_than_the_longest_edge() -> Result<()> {
        for (size, expected) in [((2, 3), (2, 3)), ((EDGE * 2, EDGE / 2), (EDGE, EDGE / 4))] {
            let jpeg = shown(&png(size.0, size.1)?)?;
            assert!(jpeg.len() <= LIMIT);
            assert!(jpeg.starts_with(&[0xff, 0xd8]));
            assert_eq!(decode(&jpeg)?.dimensions(), expected);
        }
        assert!(decode(b"not an image").is_err());
        Ok(())
    }
}
